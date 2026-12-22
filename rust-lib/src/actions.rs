//! Business operations. Each is a single semantic operation that owns its
//! locking: operations that call into libchat take the client lock ([`module`])
//! for the call; the read methods and the recording of results take the display
//! lock ([`with_display`]). A mutation takes the client lock then the display
//! lock — never the reverse — so the two can't deadlock. `lib.rs` invokes these
//! from the `ChatModule` trait implementation.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use account_log::{
    AccountEntry, AccountLog, AccountLogDraft, AccountLogError, Ed25519SigningKey, EntryData,
};
use components::{CachedAuth, HttpAuthClient};
use logos_account::{
    Account, AccountError, AccountProvider, AccountPublisher, AccountResolver, ChatRead, ChatWrite,
    Ed25519VerifyingKey, ProfileRead, ProfileWrite,
};
use logos_generic_chat::{
    ChatClientBuilder, ClientError, ContactRegistry, ConvoStatus, DebugData, GroupMetadata,
    Installation, PendingInstallation, RegistryPublishMode, SqliteStore, StorageConfig,
};
use message_store::Direction;
use serde_json::Value;

use crate::delivery::{delivery_outcome, SdkDelivery, SdkPublisher, Subscribes};
use crate::display_name::DisplayNameError;
use crate::status;
use crate::{Conversation, GroupMember, Message, Status};

/// The devnet registry: DirectV1 publishes this installation's key package there
/// and fetches a peer's, and every account's log lives there too. Used unless
/// [`REGISTRY_URL_ENV`] names another one.
const DEFAULT_REGISTRY_URL: &str = "https://devnet.chat-kc.logos.co";

/// Environment variable overriding [`DEFAULT_REGISTRY_URL`], read at `init`.
const REGISTRY_URL_ENV: &str = "LOGOS_CHAT_CONTACT_REGISTRY_URL";

/// Environment variable naming a JSON file whose object is passed to
/// delivery_module's `createNode` as is, in place of the config built from
/// `delivery_preset`. Read at `init`.
const DELIVERY_CONFIG_PATH_ENV: &str = "LOGOS_CHAT_DELIVERY_CONFIG_PATH";

/// How long a held account log confirms a peer's signer before re-fetching,
/// and so how long a revoked signer can still pass.
const AUTH_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

/// How long [`status`] waits for delivery's answer before it gives the last
/// availability delivery reported.
const STATUS_READ_TIMEOUT: Duration = Duration::from_secs(2);

use crate::module::{
    module, now_ms, short_label, with_display, with_display_mut, Availability, Client,
    DeliveryState, DeliveryStateKind, Display, ModuleState, LIBCHAT_PERSISTENCE_ENABLED,
};
use crate::names::Names;
use crate::persistence::{self, display_message, ChatSession, ConversationKind};

/// Failure modes for the steady-state methods (post-`initialize`).
#[derive(Debug, thiserror::Error)]
pub(crate) enum CoreError {
    #[error("module not initialised")]
    NotInit,
    #[error("conversation not found")]
    NotFound,
    #[error("{0}")]
    Internal(String),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("conversation is from a previous session and kept for its history only")]
    HistoryOnly,
    #[error("chat.db: {0}")]
    Store(#[from] rusqlite::Error),
    #[error(transparent)]
    DisplayName(#[from] DisplayNameError),
    #[error("publishing the account's log failed: {0}")]
    Account(#[from] AccountError),
}

/// Failure modes for [`initialize`].
#[derive(Debug, thiserror::Error)]
pub(crate) enum InitError {
    #[error("host did not assign an instance persistence path; start the host with a session or config dir")]
    NoPersistencePath,
    #[error("{0}")]
    Internal(String),
    #[error("{0}")]
    Delivery(String),
}

/// Character cap for a conversation-list preview. Mirrored on the UI so live and
/// rehydrated previews agree.
const PREVIEW_MAX_CHARS: usize = 160;

// ── Lifecycle ────────────────────────────────────────────────────────────────

pub(crate) fn initialize() -> Result<ModuleState, InitError> {
    // A host that never set a persistence base path still stamps a context, with
    // the path left empty, so emptiness is the "host not configured" signal.
    let persistence_path = crate::context()
        .map(|ctx| ctx.instance_persistence_path)
        .filter(|path| !path.is_empty())
        .ok_or(InitError::NoPersistencePath)?;
    fs::create_dir_all(&persistence_path).map_err(|e| {
        InitError::Internal(format!("cannot create instance persistence path: {e}"))
    })?;

    // Static key derived from the persistence path, for `identity.db` and
    // `chat.db`. Not secret; satisfies SQLCipher's keying requirement. A
    // user-provided passphrase is a future enhancement.
    let key = format!("rust-chat-{}", persistence_path.replace('/', "_"));

    // Storage backs libchat's identity and MLS/crypto state. Ephemeral by
    // default (see `LIBCHAT_PERSISTENCE_ENABLED`): DirectV1 has no reload path yet, so an
    // in-memory store is honest about conversations not surviving a restart. The
    // SQLCipher path stays here, behind the switch, for when reload lands.
    let storage = if LIBCHAT_PERSISTENCE_ENABLED {
        let db_path = format!("{persistence_path}/identity.db");
        SqliteStore::new(StorageConfig::Encrypted {
            path: db_path,
            key: key.clone(),
        })
        .map_err(|e| InitError::Internal(format!("open store failed: {e}")))?
    } else {
        SqliteStore::in_memory()
    };

    // The transport's inbound channel: the bridge worker feeds `inbound_tx` from
    // delivery_module's `messageReceived`, the client's worker drains the rx (via
    // `Transport::inbound`). The subscribe channel carries the subscriptions the core
    // makes before the node has started to the bridge, which forwards them to
    // delivery_module once it has. The accepted channel carries the message hash of
    // each send delivery_module accepted, which the bridge matches against the
    // outcomes it reports, and the reports channel carries what the client learns of
    // a send (via `Transport::delivery_reports`). The fetched channel carries what a
    // fetch found in Store to the bridge, which forwards it to the client.
    let (inbound_tx, inbound_rx) = crossbeam_channel::unbounded();
    let (subscribe_tx, subscribe_rx) = crossbeam_channel::unbounded();
    let subscribes = Subscribes::default();
    let (accepted_tx, accepted_rx) = crossbeam_channel::unbounded();
    let (reports_tx, reports_rx) = crossbeam_channel::unbounded();
    let (fetched_tx, fetched_rx) = crossbeam_channel::unbounded();

    // Do the fallible *local* setup (store open, client build) before touching
    // delivery_module. The node's lifecycle is irreversible — createNode rejects
    // duplicates and start is not idempotent (see the TODO in
    // `start_delivery_bootstrap`) — so a build failure must abort init before any
    // node exists; otherwise a partial init would strand a started, unowned node
    // with no workers and no way to stop it. Building the client subscribes the
    // core's inbound addresses, which queue on `subscribe_rx` until the node starts.
    //
    // The account outlives a launch, kept in `chat.db`, but the installation does
    // not (see `LIBCHAT_PERSISTENCE_ENABLED`): each launch publishes the account's
    // log endorsing a new installation key, so a peer given only the account
    // address resolves this installation and opens a DirectV1 conversation. The
    // same server checks every other participant against their account's log.
    let chat_db = persistence::open(&PathBuf::from(format!("{persistence_path}/chat.db")), &key)
        .map_err(|e| InitError::Internal(format!("open chat.db failed: {e}")))?;
    let registry_url = registry_url(env_override(REGISTRY_URL_ENV));
    tracing::info!("contact registry: {registry_url}");
    let auth = HttpAuthClient::new(&registry_url);
    let start = start_installation(&chat_db, auth.clone())?;
    let transport = SdkDelivery::new(
        inbound_rx,
        reports_rx,
        SdkPublisher::new(
            subscribe_tx,
            subscribes.clone(),
            accepted_tx,
            reports_tx.clone(),
            fetched_tx,
        ),
    );
    // Submit over the registry's HTTP API, which acknowledges each bundle. The
    // delivery wire it offers instead is fire-and-forget, so a rejected bundle
    // would surface only as a peer failing to resolve us much later.
    let registry = ContactRegistry::new(
        transport.publisher(),
        &registry_url,
        RegistryPublishMode::Http,
    );
    let (client, events) = ChatClientBuilder::new(start.installation)
        .transport(transport)
        .registration(registry)
        .auth(CachedAuth::new(auth, AUTH_CACHE_TTL))
        .storage(storage)
        .build()
        .map_err(|e| InitError::Internal(format!("client build failed: {e}")))?;

    // The address a peer needs to open a DirectV1 conversation with us: the
    // account address. Cached in the display so `get_address` needn't take the
    // client lock.
    let address = client.addr().to_string();

    // The chat list and its messages outlive the client's in-memory state, so a
    // conversation from a previous session reads back, kept for its history only
    // unless the client still holds it.
    let mut state = persistence::load_state(&chat_db)
        .map_err(|e| InitError::Internal(format!("read chat.db failed: {e}")))?;
    let live = client
        .list_all_conversations()
        .map_err(|e| InitError::Internal(format!("list_all_conversations failed: {e}")))?;
    for session in state.chats.values_mut() {
        session.history_only = !live.contains(&session.chat_id);
        if !session.history_only {
            let protocol = client
                .convo_type(&session.chat_id)
                .map_err(|e| InitError::Internal(format!("reading {}: {e}", session.chat_id)))?;
            session.protocol = Some(protocol.to_owned());
        }
    }

    // Register listeners before the node starts — `connectionStateChanged` and
    // `nodeStarted` fire during start and are not re-emitted, so a late
    // subscribe misses them.
    // The subscriptions are handed to the bridge worker, which polls them; nothing
    // arrives until `start_delivery_bootstrap` starts the node.
    let mut dm = crate::modules().delivery_module;
    let messages_sub = dm
        .on_message_received()
        .map_err(|e| InitError::Delivery(format!("subscribe(messageReceived) failed: {e}")))?;
    let started_sub = dm
        .on_node_started()
        .map_err(|e| InitError::Delivery(format!("subscribe(nodeStarted) failed: {e}")))?;
    let sends = crate::inbound::SendEvents {
        accepted: accepted_rx,
        propagated: dm.on_message_propagated().map_err(|e| {
            InitError::Delivery(format!("subscribe(messagePropagated) failed: {e}"))
        })?,
        failed: dm
            .on_message_error()
            .map_err(|e| InitError::Delivery(format!("subscribe(messageError) failed: {e}")))?,
        reports: reports_tx,
    };
    let conn_sub = match dm.on_connection_state_changed() {
        Ok(sub) => Some(sub),
        Err(e) => {
            // Non-fatal: messaging still works; we just won't surface
            // delivery_state changes pushed by the node.
            tracing::error!("init: subscribe(connectionStateChanged) failed: {e}");
            None
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let receives = crate::inbound::ReceiveEvents {
        messages: messages_sub,
        fetched: fetched_rx,
        inbound_tx,
    };
    let inbound_thread = crate::inbound::spawn_bridge(
        stop.clone(),
        receives,
        started_sub,
        conn_sub,
        subscribe_rx,
        subscribes.clone(),
        sends,
    );
    let event_thread = crate::inbound::spawn_events(events, subscribes.clone());
    let (name_reads, names_thread) = crate::names::spawn(HttpAuthClient::new(&registry_url));

    // Seed the display state read by the getters.
    with_display_mut(|d| {
        d.state = state;
        d.chat_db = Some(chat_db);
        d.delivery_state = DeliveryState::initialising();
        d.address = address;
        d.own_name = start.name;
        d.names = Names::new(name_reads);
    });

    Ok(ModuleState {
        client,
        account: start.account,
        inbound_stop: stop,
        inbound_thread: Some(inbound_thread),
        event_thread: Some(event_thread),
        subscribes,
        names_thread: Some(names_thread),
    })
}

/// What a launch runs as.
struct Start<P> {
    /// The account kept in `chat.db`.
    account: Account<P>,
    /// A new installation, which the account's log endorses.
    installation: Installation,
    /// The name the account's log gives it, empty for none.
    name: String,
}

/// Run as the account kept in `chat.db`, making and keeping one on the first
/// launch, with a new installation that its log endorses in place of the
/// earlier ones.
///
/// An installation does not survive a restart. Its key alone could not be
/// invited back into a group it was in, since the group still counts that key
/// as a member. So each launch makes a new installation. The earlier ones are
/// revoked because a new conversation adds every installation the log
/// endorses, and fails when one has no key package left on the registry.
/// Neither is needed once an installation survives a restart.
fn start_installation<P>(chat_db: &rusqlite::Connection, provider: P) -> Result<Start<P>, InitError>
where
    P: AccountProvider + AccountPublisher + Clone,
{
    let seed = persistence::account_seed(chat_db)
        .map_err(|e| InitError::Internal(format!("read account from chat.db failed: {e}")))?;
    let signing_key = match seed {
        Some(seed) => Ed25519SigningKey::from_seed(&seed),
        None => {
            let signing_key = Ed25519SigningKey::generate();
            // Kept before anything is published under it, so no published
            // account is lost to a failed write.
            persistence::save_account_seed(chat_db, &signing_key.seed())
                .map_err(|e| InitError::Internal(format!("keep account in chat.db failed: {e}")))?;
            signing_key
        }
    };
    let mut account = Account::from_signing_key(signing_key, provider.clone());
    let addr = account.addr();

    let mut resolver = AccountResolver::new(provider);
    let (earlier, name) = match resolver.resolve(&addr) {
        Ok(Some(log)) => (
            chat_signer_entries(log.as_ref())
                .map_err(|e| InitError::Internal(format!("read account log failed: {e}")))?,
            log.display_name().unwrap_or_default().to_owned(),
        ),
        Ok(None) => (Vec::new(), String::new()),
        Err(e) => return Err(InitError::Internal(format!("read account log failed: {e}"))),
    };

    let pending = PendingInstallation::generate();
    let key = Ed25519VerifyingKey::from_canonical_slice(&pending.endorsement_request())
        .map_err(|e| InitError::Internal(format!("read installation key failed: {e}")))?;
    earlier
        .iter()
        .fold(account.update(), |update, &index| update.revoke(index))
        .endorse_chat_signer(&key)
        .publish()
        .map_err(|e| InitError::Internal(format!("publish account failed: {e}")))?;
    Ok(Start {
        installation: pending.complete(addr),
        account,
        name,
    })
}

/// The indices of the entries in `log` that endorse its chat signers, which is
/// what a revoke names.
fn chat_signer_entries(log: &AccountLog) -> Result<Vec<u32>, AccountLogError> {
    let signers: Vec<[u8; 32]> = log.chat_signers().iter().map(|k| k.to_bytes()).collect();
    // Matched by key alone: only this module writes this account's log, and its
    // drafts never leave a key live twice, so each key names one entry.
    Ok(AccountLogDraft::from_log(log)?
        .live_entries()
        .into_iter()
        .filter_map(|live| match live.entry {
            AccountEntry::Add {
                data: EntryData::Ed25519Key(key),
                ..
            } if signers.contains(key) => Some(live.index),
            _ => None,
        })
        .collect())
}

/// A set, non-empty environment variable's value.
fn env_override(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The contact registry to use: `override_url` when given, else the devnet one.
fn registry_url(override_url: Option<String>) -> String {
    override_url.unwrap_or_else(|| DEFAULT_REGISTRY_URL.to_owned())
}

/// The `createNode` config and a label naming its source, for logs and for
/// telling this module's own node from an adopted one.
///
/// With `config_path`, the file's contents must parse as a JSON object and are
/// used verbatim; otherwise the config is the layered shape for `preset`, with
/// kademlia inside the node: this module does not depend on `libp2p_module`,
/// where delivery_module runs it by default.
///
/// # Errors
/// When the file cannot be read, or does not hold a JSON object.
fn delivery_config(preset: &str, config_path: Option<&str>) -> Result<(String, String), String> {
    let Some(path) = config_path else {
        // The layered app-developer shape from delivery_module's docs. Only
        // wrapper keys may sit at the top level: any bare key (a top-level
        // logLevel included) reroutes the config to the legacy flat parser,
        // whose port defaults are fixed values — the layered path defaults
        // every unpinned listening port to 0 (OS-assigned), which is what keeps
        // instances sharing a host apart.
        let config = serde_json::json!({
            "mode": "Core",
            "preset": preset,
            "messagingOverrides": { "logLevel": "ERROR", "pluginKadDiscovery": false },
        });
        return Ok((config.to_string(), format!("preset {preset}")));
    };
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("{DELIVERY_CONFIG_PATH_ENV}: cannot read {path}: {e}"))?;
    let config: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("{DELIVERY_CONFIG_PATH_ENV}: {path} is not valid JSON: {e}"))?;
    if !config.is_object() {
        return Err(format!(
            "{DELIVERY_CONFIG_PATH_ENV}: {path} must hold a JSON object"
        ));
    }
    Ok((config.to_string(), format!("config file {path}")))
}

/// The config source (see [`delivery_config`]) this process last created
/// delivery_module's node from. This module never stops the node, so an init
/// after `shutdown` is refused by the node an earlier init created: this
/// module's own, not an adopted one.
static OWN_NODE_SOURCE: Mutex<Option<String>> = Mutex::new(None);

fn own_node_source() -> MutexGuard<'static, Option<String>> {
    OWN_NODE_SOURCE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bootstrap delivery_module's node and report readiness, asynchronously.
///
/// Called by `lib.rs` *after* the module state is installed and the module lock
/// is released, so the async completion callbacks acquire a free lock and never
/// re-enter it. createNode → start are chained (start rejects until the node
/// exists), with a getNodeInfo between them when createNode is refused, and
/// every step runs off the dispatch (Qt event-loop) thread, so bootstrap, which
/// can take tens of seconds, never blocks it.
///
/// Readiness (`online`) is reported on delivery's `nodeStarted`, not on `start`'s
/// answer, which comes seconds before the node can send; the bridge worker
/// then forwards the core's queued inbound-address subscriptions to delivery_module
/// (see `inbound::forward_subscriptions`). We do NOT use delivery's earlier
/// `connectionStateChanged=Connected`, which fires mid-bootstrap ~tens of seconds
/// before the transport can service a call (gating the UI on it lets actions run
/// into the IPC timeout). The bridge worker keeps consuming connectionStateChanged
/// for reconnect/offline handling once we're started.
///
/// TODO: delivery_module's lifecycle should be owned by the host, not the
/// consumer. createNode rejects duplicates and start is not idempotent, so the
/// first consumer to bootstrap configures the node for every consumer after it;
/// this module then joins that node and reports it as adopted. Drop these calls
/// once the host bootstraps delivery_module and exposes it ready-to-use.
pub(crate) fn start_delivery_bootstrap(preset: &str) {
    let config_path = env_override(DELIVERY_CONFIG_PATH_ENV);
    let (config_json, source) = match delivery_config(preset, config_path.as_deref()) {
        Ok(config) => config,
        Err(e) => {
            tracing::error!("init: {e}");
            set_delivery_error(e);
            return;
        }
    };
    tracing::info!("init: creating the delivery node from {source}");

    crate::modules()
        .delivery_module
        .create_node_async(&config_json, move |res| match delivery_outcome(res) {
            Ok(_) => {
                *own_node_source() = Some(source);
                start_node();
            }
            Err(reason) => join_existing_node(source, reason),
        });
}

/// After a refused createNode: start the node that already exists, adopted
/// unless this process created it from `source`, or fail with createNode's
/// `reason` when there is none. delivery_module refuses a second createNode
/// before it reads the config, and answers getNodeInfo only while a node
/// exists, so an answer means the refusal was for that node.
fn join_existing_node(source: String, reason: String) {
    crate::modules()
        .delivery_module
        .get_node_info_async("Version", move |res| match delivery_outcome(res) {
            Ok(_) => {
                let adopted = own_node_source().as_deref() != Some(source.as_str());
                if adopted {
                    tracing::warn!(
                        "delivery_module already has a node this module did not create \
                         from {source}; joining it with the settings it was created with"
                    );
                }
                with_display_mut(|d| d.delivery_state.adopted = adopted);
                start_node();
            }
            Err(_) => set_delivery_error(format!("delivery_module.createNode failed: {reason}")),
        });
}

/// Bootstrap step 2 of 2: start the node. Its outcome arrives as `nodeStarted`
/// (see `record_node_started`).
fn start_node() {
    // Before the dispatch: on a running node `nodeStarted` can arrive before
    // `start`'s own answer.
    with_display_mut(|d| d.delivery_state.starting = true);
    crate::modules().delivery_module.start_async(|res| {
        if let Err(e) = delivery_outcome(res) {
            with_display_mut(|d| {
                d.delivery_state.starting = false;
                set_delivery_state(
                    d,
                    DeliveryStateKind::Error,
                    &format!("delivery_module.start failed: {e}"),
                );
            });
        }
    });
}

/// Record an async-bootstrap failure in delivery_state, which is what logs it.
fn set_delivery_error(detail: String) {
    with_display_mut(|d| set_delivery_state(d, DeliveryStateKind::Error, &detail));
}

/// Whether to run the bootstrap again: true once for a bootstrap that failed
/// before the node started, which moves delivery_state back to initialising.
pub(crate) fn claim_delivery_retry() -> bool {
    with_display_mut(|d| {
        if d.delivery_state.state != DeliveryStateKind::Error || d.delivery_state.started {
            return false;
        }
        set_delivery_state(d, DeliveryStateKind::Initialising, "");
        true
    })
}

/// Consumes `ms`: signals the inbound worker to stop, joins it, and resets the
/// display, closing `chat.db`, so a re-init starts clean. Called by `lib.rs`
/// after taking the singleton out of the module lock so the worker doesn't
/// deadlock on its own next acquire.
pub(crate) fn shutdown(mut ms: ModuleState) {
    ms.inbound_stop.store(true, Ordering::Relaxed);
    if let Some(handle) = ms.inbound_thread.take() {
        // Bounded by inbound::POLL_INTERVAL; ~50 ms worst case.
        let _ = handle.join();
    }
    // Drop the client so its worker stops and its event sender disconnects; the
    // event consumer then ends its loop and can be joined.
    drop(ms.client);
    ms.subscribes.close();
    if let Some(handle) = ms.event_thread.take() {
        let _ = handle.join();
    }
    with_display_mut(|d| *d = Display::default());
    if let Some(handle) = ms.names_thread.take() {
        let _ = handle.join();
    }
}

/// Run `f` with the libchat client under the module lock, mapping "no client"
/// (not initialised) and the unreachable poisoned lock to a [`CoreError`].
fn with_client<R>(f: impl FnOnce(&mut Client) -> R) -> Result<R, CoreError> {
    with_state(|ms| f(&mut ms.client))
}

/// Run `f` with the module state under the module lock, as [`with_client`].
fn with_state<R>(f: impl FnOnce(&mut ModuleState) -> R) -> Result<R, CoreError> {
    match module().with_state_mut(f) {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err(CoreError::NotInit),
        Err(_) => Err(CoreError::Internal("module lock poisoned".into())),
    }
}

/// Write a chat's row to `chat.db`, so a failed write surfaces to the caller
/// instead of being reported as success and then vanishing on the next
/// restart.
fn persist_chat(d: &Display, chat_id: &str) -> Result<(), CoreError> {
    let chat_db = d.chat_db.as_ref().ok_or(CoreError::NotInit)?;
    let session = d.state.chats.get(chat_id).ok_or(CoreError::NotFound)?;
    persistence::save_chat(chat_db, session)?;
    Ok(())
}

/// `None` for an empty string, the empty-means-unset convention shared with
/// nicknames and a group's optional name/description.
fn non_empty(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// A message of the conversation `convo_id`, recorded in the chat of the same
/// id: each conversation is its own chat until a rule bundles several.
fn chat_message(
    convo_id: &str,
    direction: Direction,
    timestamp_ms: u64,
    content: &[u8],
) -> message_store::Message {
    message_store::Message {
        chat_id: convo_id.to_owned(),
        convo_id: convo_id.to_owned(),
        direction,
        sender_account: None,
        sender_installation: None,
        message_id: None,
        timestamp_ms: timestamp_ms as i64,
        content: content.to_vec(),
    }
}

/// Record `message` in `chat.db`, with its chat's row when `chat_changed`, and
/// append it to the chat's list. The list takes it even when the write fails,
/// as the message was already sent or decrypted. No-op for a chat that is gone.
fn record_message(
    d: &mut Display,
    message: message_store::Message,
    chat_changed: bool,
) -> Result<(), CoreError> {
    let Some(session) = d.state.chats.get_mut(&message.chat_id) else {
        return Ok(());
    };
    let chat_db = d.chat_db.as_mut().ok_or(CoreError::NotInit)?;
    let recorded =
        persistence::record_message(chat_db, chat_changed.then_some(&*session), &message);
    session.messages.push(display_message(message, false));
    recorded?;
    Ok(())
}

/// Fails unless `convo_id` is a conversation of this session:
/// [`CoreError::NotFound`] for an unknown one, [`CoreError::HistoryOnly`] for
/// one kept from a previous session.
fn check_live(convo_id: &str) -> Result<(), CoreError> {
    match with_display(|d| d.state.chats.get(convo_id).map(|s| s.history_only)) {
        None => Err(CoreError::NotFound),
        Some(true) => Err(CoreError::HistoryOnly),
        Some(false) => Ok(()),
    }
}

/// The protocol `convo_id` runs. A client error is logged and reads as
/// unknown.
fn protocol(convo_id: &str) -> Option<String> {
    match with_client(|client| client.convo_type(convo_id)) {
        Ok(Ok(protocol)) => Some(protocol.to_owned()),
        Ok(Err(e)) => {
            tracing::warn!("reading the protocol of {convo_id} failed: {e}");
            None
        }
        Err(e) => {
            tracing::warn!("reading the protocol of {convo_id}: {e}");
            None
        }
    }
}

// ── Identity ─────────────────────────────────────────────────────────────────

/// The account's address, which a peer needs to open a DirectV1 conversation
/// with this account (pass it to their `create_conversation`).
/// Read from the cached display value, so it returns the empty string before
/// `init`.
pub(crate) fn get_address() -> String {
    with_display(|d| d.address.clone())
}

/// The name the account at `address` presents itself under, as
/// `get_display_name` reports it.
pub(crate) fn display_name(address: &str) -> String {
    with_display_mut(|d| {
        if address == d.address {
            d.own_name.clone()
        } else {
            d.names.get(address)
        }
    })
}

/// Publish `name` as the account's own, and raise `display_name_changed` for
/// its address. The name it already has publishes nothing.
pub(crate) fn set_display_name(name: &str) -> Result<(), CoreError> {
    let name = crate::display_name::validate(name)?;
    // Under the module lock, so two renames publish one after the other and the
    // name held is the one published last.
    let published = with_state(|ms| -> Result<bool, CoreError> {
        if with_display(|d| d.own_name == name) {
            return Ok(false);
        }
        ms.account.update().set_display_name(name).publish()?;
        with_display_mut(|d| d.own_name = name.to_owned());
        Ok(true)
    })??;
    if published {
        tracing::info!("published a new display name");
        // The name held, not `name`: a later rename can report before this one,
        // and the last report must name what is held.
        let (address, held) = with_display(|d| (d.address.clone(), d.own_name.clone()));
        crate::emit_display_name_changed(&address, &held);
    }
    Ok(())
}

// ── Conversations ────────────────────────────────────────────────────────────

/// Open a DirectV1 conversation with `peer_address` (the peer's installation
/// address from their `get_address`). This sends an MLS Welcome to the peer; the
/// first message is sent separately via `send_message` once the peer has joined.
/// Returns the local conversation id.
pub(crate) fn create_conversation(peer_address: &str) -> Result<String, CoreError> {
    // libchat op under the client lock. Publish is async (see SdkDelivery), so
    // this returns without blocking on the network.
    let chat_id = with_client(|client| client.create_direct_conversation(peer_address))??;

    tracing::info!("created direct conversation {chat_id}");
    let peer_label = short_label(&chat_id).to_owned();
    let protocol = protocol(&chat_id);
    with_display_mut(|d| {
        d.state.chats.insert(
            chat_id.clone(),
            ChatSession {
                chat_id: chat_id.clone(),
                nickname: None,
                kind: ConversationKind::Direct,
                name: None,
                description: None,
                protocol,
                peer: Some(peer_address.to_owned()),
                messages: Vec::new(),
                older_messages: 0,
                history_only: false,
            },
        );
        persist_chat(d, &chat_id)
    })?;
    crate::emit_conversation_created(
        &chat_id,
        true,
        &peer_label,
        ConversationKind::Direct.as_str(),
        "",
        "",
    );

    Ok(chat_id)
}

/// Create a GroupV3 conversation with this installation as its only member;
/// peers are invited afterwards via [`add_group_members`]. `name` and `desc` are
/// the group's shared metadata, carried to every joiner; both may be empty.
/// Returns the conversation id, which every member observes once joined.
pub(crate) fn create_group_conversation(name: &str, desc: &str) -> Result<String, CoreError> {
    let chat_id = with_client(|client| {
        client.create_group_conversation(&[], GroupMetadata::new(name, desc))
    })??;

    tracing::info!("created group conversation {chat_id}");

    let label = short_label(&chat_id).to_owned();
    let protocol = protocol(&chat_id);
    with_display_mut(|d| {
        d.state.chats.insert(
            chat_id.clone(),
            ChatSession {
                chat_id: chat_id.clone(),
                nickname: None,
                kind: ConversationKind::Group,
                name: non_empty(name),
                description: non_empty(desc),
                protocol,
                peer: None,
                messages: Vec::new(),
                older_messages: 0,
                history_only: false,
            },
        );
        persist_chat(d, &chat_id)
    })?;
    crate::emit_conversation_created(
        &chat_id,
        true,
        &label,
        ConversationKind::Group.as_str(),
        name,
        desc,
    );

    Ok(chat_id)
}

/// Invite every installation the accounts at `peer_addresses` endorse into an
/// existing group conversation, in one commit. This installation commits the
/// add at once and sends the welcomes when it finalizes that commit, about two
/// minutes later, so the peers join some time after this returns. Until then a
/// further add from this installation fails, unless it names only current
/// members.
pub(crate) fn add_group_members(convo_id: &str, peer_addresses: &[&str]) -> Result<(), CoreError> {
    check_live(convo_id)?;

    with_client(|client| client.add_group_participants(convo_id, peer_addresses))??;
    crate::emit_conversation_updated(convo_id);
    Ok(())
}

/// The roster of the conversation `convo_id`, one [`GroupMember`] per
/// installation: its committed members, then the invites whose commit has not
/// landed; a direct conversation reports both participants. This is a plain
/// list with no error channel, mirroring `get_messages`: an unknown
/// conversation, or a client error, yields an empty array (the client error is
/// logged).
pub(crate) fn list_group_members(convo_id: &str) -> Vec<GroupMember> {
    if check_live(convo_id).is_err() {
        return Vec::new();
    }
    let roster = with_client(|client| {
        Ok::<_, ClientError>((client.members(convo_id)?, client.pending_members(convo_id)?))
    });
    match roster {
        Ok(Ok((committed, invited))) => committed
            .into_iter()
            .map(|member| (member, false))
            .chain(invited.into_iter().map(|member| (member, true)))
            .map(|(member, pending)| GroupMember {
                address: member.account.to_string(),
                pending,
            })
            .collect(),
        Ok(Err(e)) => {
            tracing::warn!("list_group_members failed: {e}");
            Vec::new()
        }
        Err(e) => {
            tracing::warn!("list_group_members: {e}");
            Vec::new()
        }
    }
}

/// What `convo_id` reports about itself for debugging, each member entry
/// naming the account its signer acts for.
pub(crate) fn get_debug_data(convo_id: &str) -> Result<DebugData, CoreError> {
    check_live(convo_id)?;
    let data = with_client(|client| {
        let mut data = client.debug_data(convo_id)?;
        if data.contains_key("members") {
            let accounts: Vec<(String, String)> = client
                .members(convo_id)?
                .into_iter()
                .map(|member| (member.signer_key.to_string(), member.account.to_string()))
                .collect();
            name_accounts(&mut data, &accounts);
        }
        Ok::<_, ClientError>(data)
    })??;
    Ok(data)
}

/// Add `account` to each entry of the debug data's `members` whose `signer`
/// `accounts` pairs with one.
fn name_accounts(data: &mut DebugData, accounts: &[(String, String)]) {
    let Some(serde_json::Value::Array(members)) = data.get_mut("members") else {
        return;
    };
    for member in members.iter_mut().filter_map(|m| m.as_object_mut()) {
        let signer = member.get("signer").and_then(|s| s.as_str());
        if let Some((_, account)) = accounts
            .iter()
            .find(|(key, _)| Some(key.as_str()) == signer)
        {
            member.insert("account".to_owned(), account.clone().into());
        }
    }
}

/// How the conversation `convo_id` is doing. Like `list_group_members` it has
/// no error channel: an unknown or history-only conversation, or a client error
/// (logged), reads as "unknown".
pub(crate) fn get_conversation_status(convo_id: &str) -> &'static str {
    if check_live(convo_id).is_err() {
        return "unknown";
    }
    match with_client(|client| client.conversation_status(convo_id)) {
        Ok(Ok(status)) => status::status_str(status),
        Ok(Err(e)) => {
            tracing::warn!("get_conversation_status failed: {e}");
            "unknown"
        }
        Err(e) => {
            tracing::warn!("get_conversation_status: {e}");
            "unknown"
        }
    }
}

/// Ask libchat to repair the conversation `convo_id`; what that takes, and
/// whether there is anything to do, is libchat's call.
pub(crate) fn repair_conversation(convo_id: &str) -> Result<(), CoreError> {
    check_live(convo_id)?;
    with_client(|client| client.repair_conversation(convo_id))??;
    tracing::info!("repair_conversation {convo_id}");
    Ok(())
}

pub(crate) fn list_conversations() -> Vec<Conversation> {
    with_display(|d| {
        d.state
            .chats
            .values()
            .map(|s| Conversation {
                convo_id: s.chat_id.clone(),
                nickname: s.nickname.clone(),
                message_count: (s.older_messages + s.messages.len()) as i64,
                last_activity_ms: s.messages.last().map_or(0, |m| m.timestamp_ms as i64),
                kind: s.kind.as_str().to_string(),
                protocol: s.protocol.clone(),
                peer: s.peer.clone(),
                name: s.name.clone(),
                description: s.description.clone(),
                preview: s
                    .messages
                    .last()
                    .map(|m| m.content.chars().take(PREVIEW_MAX_CHARS).collect()),
                history_only: s.history_only,
            })
            .collect()
    })
}

pub(crate) fn get_messages(convo_id: &str) -> Vec<Message> {
    with_display(|d| {
        d.state
            .chats
            .get(convo_id)
            .map(|s| s.messages.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|m| Message {
                from_self: m.from_self,
                content: m.content.clone(),
                timestamp_ms: m.timestamp_ms as i64,
                sender: m.sender.clone(),
                message_id: m.message_id.clone(),
                delivered: m.delivered,
            })
            .collect()
    })
}

pub(crate) fn send_message(convo_id: &str, content: &str) -> Result<(), CoreError> {
    // The convo must exist before we encrypt+send. A concurrent delete between
    // this check and the record below is a benign race (the message goes out but
    // isn't kept for a convo the user just removed).
    check_live(convo_id)?;

    let message_id = with_client(|client| client.send_message(convo_id, content.as_bytes()))??;

    // Size, never the text: this file is handed to whoever is diagnosing a run,
    // and the one thing a chat log must not leak is what was said.
    tracing::info!("sent {} bytes to {convo_id}", content.len());

    let ts = now_ms();
    // Record before emitting: the message is already on the wire, but if the
    // local write fails we report failure rather than paint a "sent" bubble
    // the next restart would lose.
    let message = message_store::Message {
        message_id: Some(message_id.clone()),
        ..chat_message(convo_id, Direction::Sent, ts, content.as_bytes())
    };
    with_display_mut(|d| record_message(d, message, false))?;
    crate::emit_message_sent(convo_id, content, ts as i64, &message_id);
    Ok(())
}

pub(crate) fn set_conversation_nickname(convo_id: &str, nickname: &str) -> Result<(), CoreError> {
    with_display_mut(|d| {
        let session = d.state.chats.get_mut(convo_id).ok_or(CoreError::NotFound)?;
        session.nickname = if nickname.is_empty() {
            None
        } else {
            Some(nickname.to_string())
        };
        persist_chat(d, convo_id)
    })?;
    crate::emit_conversation_updated(convo_id);
    Ok(())
}

pub(crate) fn delete_conversation(convo_id: &str) -> Result<(), CoreError> {
    with_display_mut(|d| {
        if !d.state.chats.contains_key(convo_id) {
            return Err(CoreError::NotFound);
        }
        let chat_db = d.chat_db.as_mut().ok_or(CoreError::NotInit)?;
        persistence::delete_chat(chat_db, convo_id)?;
        d.state.chats.remove(convo_id);
        d.state.deleted.insert(convo_id.to_owned());
        Ok(())
    })?;
    crate::emit_conversation_deleted(convo_id);
    Ok(())
}

// ── Status ───────────────────────────────────────────────────────────────────

/// Asks delivery for the availability, because its events leave out a budget
/// that only went down. Falls back to the last one reported.
pub(crate) fn status() -> Status {
    let current = with_display(|d| d.delivery_state.started)
        .then(|| {
            crate::modules()
                .delivery_module
                .get_connection_state_with_timeout(STATUS_READ_TIMEOUT)
        })
        .and_then(|res| delivery_outcome(res).ok())
        .map(|state| Availability::new(&state["send"], &state["receive"]));
    with_display(|d| {
        let availability = current.unwrap_or_else(|| d.delivery_state.availability.clone());
        Status {
            convo_count: d.state.chats.len() as i64,
            delivery_state: d.delivery_state.state.as_str().to_string(),
            detail: d.delivery_state.detail.clone(),
            delivery_adopted: d.delivery_state.adopted,
            send: availability.send.into_iter().collect(),
            receive: availability.receive.into_iter().collect(),
        }
    })
}

// ── Inbound-side helpers (called by inbound.rs worker) ───────────────────────

/// Update delivery state and emit a plugin event. No-op if `state` matches
/// the current value. Operates on the display, which holds delivery_state.
pub(crate) fn set_delivery_state(d: &mut Display, state: DeliveryStateKind, detail: &str) {
    let availability = d.delivery_state.availability.clone();
    update_delivery(d, state, detail, availability);
}

/// Record whether delivery can send and receive. Emits like
/// [`set_delivery_state`], with the state as it stands.
pub(crate) fn set_availability(d: &mut Display, availability: Availability) {
    let (state, detail) = (d.delivery_state.state, d.delivery_state.detail.clone());
    update_delivery(d, state, &detail, availability);
}

/// Record a delivery state and availability that arrived together, with one
/// event for both. No-op if neither changed.
pub(crate) fn update_delivery(
    d: &mut Display,
    state: DeliveryStateKind,
    detail: &str,
    availability: Availability,
) {
    let s = &mut d.delivery_state;
    let state_changed = s.state != state || s.detail != detail;
    let availability_changed = s.availability != availability;
    if !state_changed && !availability_changed {
        return;
    }
    s.state = state;
    s.detail = detail.to_owned();
    s.availability = availability;
    if state_changed {
        match (state, detail) {
            (DeliveryStateKind::Error, _) => tracing::error!("delivery failed: {detail}"),
            (_, "") => tracing::info!("delivery is {}", state.as_str()),
            _ => tracing::info!("delivery is {}: {detail}", state.as_str()),
        }
    }
    let send: Value = s.availability.send.clone().into();
    let receive: Value = s.availability.receive.clone().into();
    if availability_changed {
        tracing::info!("delivery send: {send}, receive: {receive}");
    }
    crate::emit_delivery_state_changed(state.as_str(), detail, s.adopted, &send, &receive);
}

/// Ask delivery whether it can send and receive. `connectionStateChanged` fires
/// on changes only, so a node that ran before this init has nothing to report.
pub(crate) fn read_availability() {
    crate::modules()
        .delivery_module
        .get_connection_state_async(|res| match delivery_outcome(res) {
            Ok(state) => with_display_mut(|d| {
                set_availability(d, Availability::new(&state["send"], &state["receive"]));
            }),
            Err(e) => tracing::warn!("delivery_module.getConnectionState failed: {e}"),
        });
}

/// Record delivery's `nodeStarted` as the outcome of the start this init
/// dispatched. Every consumer's start reports to every subscriber, so one this
/// init is not waiting for is ignored.
pub(crate) fn record_node_started(d: &mut Display, success: bool, message: &str) {
    if !d.delivery_state.starting {
        return;
    }
    d.delivery_state.starting = false;
    if success {
        d.delivery_state.started = true;
        set_delivery_state(d, DeliveryStateKind::Online, "");
    } else {
        set_delivery_state(
            d,
            DeliveryStateKind::Error,
            &format!("delivery_module.start failed: {message}"),
        );
    }
}

/// Record a newly-observed conversation (the client's `ConversationStarted`
/// event) and surface it, classed by `kind`. No-op for a locally-deleted or
/// already-known conversation, except that a history-only one is live again.
/// Called from the event consumer thread; a group first reads its shared
/// metadata under the client lock, then records under the display lock (the
/// two are never held at once).
pub(crate) fn record_conversation_started(convo_id: &str, kind: ConversationKind) {
    // A joiner learns a group's name and description from the client, not from a
    // local argument; a direct conversation carries none. Read it before taking
    // the display lock so the client and display locks are never nested.
    let (name, description) = if kind == ConversationKind::Group {
        match with_client(|client| client.group_metadata(convo_id)) {
            Ok(Ok(meta)) => (non_empty(&meta.name), non_empty(&meta.desc)),
            Ok(Err(e)) => {
                tracing::warn!("group_metadata failed: {e}");
                (None, None)
            }
            Err(e) => {
                tracing::warn!("group_metadata: {e}");
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    let protocol = protocol(convo_id);
    with_display_mut(|d| {
        // libchat retains crypto state across local deletes, so we still observe
        // events for deleted convos.
        if d.state.deleted.contains(convo_id) {
            return;
        }
        // Invited back into a conversation from a previous session.
        if let Some(session) = d.state.chats.get_mut(convo_id) {
            if std::mem::take(&mut session.history_only) {
                session.protocol = protocol;
                if let Err(e) = persist_chat(d, convo_id) {
                    tracing::error!("saving a conversation failed after an invite back: {e}");
                }
                crate::emit_conversation_updated(convo_id);
            }
            return;
        }
        d.state.chats.insert(
            convo_id.to_owned(),
            ChatSession {
                chat_id: convo_id.to_owned(),
                nickname: None,
                kind,
                name: name.clone(),
                description: description.clone(),
                protocol,
                peer: None,
                messages: Vec::new(),
                older_messages: 0,
                history_only: false,
            },
        );
        crate::emit_conversation_created(
            convo_id,
            false,
            short_label(convo_id),
            kind.as_str(),
            name.as_deref().unwrap_or(""),
            description.as_deref().unwrap_or(""),
        );

        // Event consumer has no caller to return to; log a failed write.
        if let Err(e) = persist_chat(d, convo_id) {
            tracing::error!("saving a conversation failed after it started: {e}");
        }
    });
}

/// Record an inbound message (the client's `MessageReceived` event) and surface
/// it. `account` is the sender's account address, `installation` the key of
/// the installation it sent from. No-op for a locally-deleted conversation; an
/// unknown conversation is created defensively (the preceding
/// `ConversationStarted` normally creates it first). Called from the event
/// consumer thread; takes only the display lock.
pub(crate) fn record_message_received(
    convo_id: &str,
    content: &[u8],
    account: &str,
    installation: &str,
) {
    with_display_mut(|d| {
        if d.state.deleted.contains(convo_id) {
            return;
        }
        tracing::info!(
            "received {} bytes in {convo_id} from {}",
            content.len(),
            short_label(account)
        );
        let ts = now_ms();
        let mut chat_changed = !d.state.chats.contains_key(convo_id);
        let session = d
            .state
            .chats
            .entry(convo_id.to_owned())
            .or_insert_with(|| ChatSession {
                chat_id: convo_id.to_owned(),
                nickname: None,
                // Defensive fallback: ConversationStarted normally creates the
                // session with the real kind and metadata before any message
                // lands here.
                kind: ConversationKind::default(),
                name: None,
                description: None,
                protocol: None,
                peer: None,
                messages: Vec::new(),
                older_messages: 0,
                history_only: false,
            });
        let peer_learned = session.kind == ConversationKind::Direct && session.peer.is_none();
        if peer_learned {
            session.peer = Some(account.to_owned());
            chat_changed = true;
        }
        let message = message_store::Message {
            sender_account: Some(account.to_owned()),
            sender_installation: Some(installation.to_owned()),
            ..chat_message(convo_id, Direction::Received, ts, content)
        };
        // Event consumer has no caller to return to; log a failed write.
        if let Err(e) = record_message(d, message, chat_changed) {
            tracing::error!("recording an inbound message failed: {e}");
        }
        crate::emit_message_received(
            convo_id,
            &String::from_utf8_lossy(content),
            ts as i64,
            account,
        );
        if peer_learned {
            crate::emit_conversation_updated(convo_id);
        }
    });
}

/// Surface a group roster change (the client's `ConversationMembersChanged`
/// event). No-op for a locally-deleted or unknown conversation. Called from the
/// event consumer thread; takes only the display lock, so it never waits on the
/// client.
pub(crate) fn record_members_changed(convo_id: &str) {
    with_display(|d| {
        if d.state.deleted.contains(convo_id) || !d.state.chats.contains_key(convo_id) {
            return;
        }
        crate::emit_members_changed(convo_id);
    });
}

/// Surface a conversation's new status (the client's
/// `ConversationStatusChanged` event). Called from the event consumer thread;
/// takes only the display lock.
pub(crate) fn record_conversation_status_changed(convo_id: &str, status: ConvoStatus) {
    let status = status::status_str(status);
    with_display(|d| {
        if d.state.deleted.contains(convo_id) || !d.state.chats.contains_key(convo_id) {
            return;
        }
        crate::emit_conversation_status_changed(convo_id, status);
    });
}

/// Surface that this installation was brought back into a conversation (the
/// client's `ConversationRejoined` event). Called from the event consumer
/// thread; takes only the display lock.
pub(crate) fn record_conversation_rejoined(convo_id: &str) {
    with_display(|d| {
        if d.state.deleted.contains(convo_id) || !d.state.chats.contains_key(convo_id) {
            return;
        }
        crate::emit_conversation_rejoined(convo_id);
    });
}

/// Surface that another member received a message this installation sent (the
/// client's `MessageDelivered` event). Called from the event consumer thread;
/// takes only the display lock.
pub(crate) fn record_message_delivered(convo_id: &str, message_id: &str) {
    with_display_mut(|d| {
        if !d.state.deleted.contains(convo_id) && mark_delivered(d, convo_id, message_id) {
            crate::emit_message_delivered(convo_id, message_id);
        }
    });
}

/// Mark a sent message delivered in `chat.db` and in its chat's list. `false`
/// for one already marked, and for an id this installation holds no message
/// under, such as a commit's.
fn mark_delivered(d: &mut Display, convo_id: &str, message_id: &str) -> bool {
    let stored = match d.chat_db.as_ref() {
        Some(chat_db) => persistence::mark_delivered(chat_db, convo_id, message_id)
            .inspect_err(|e| tracing::error!("marking a message delivered failed: {e}"))
            .unwrap_or(false),
        None => false,
    };
    let shown = d
        .state
        .chats
        .get_mut(convo_id)
        .and_then(|s| {
            s.messages
                .iter_mut()
                .find(|m| m.message_id.as_deref() == Some(message_id))
        })
        .is_some_and(|m| !std::mem::replace(&mut m.delivered, true));
    stored || shown
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use account_log::{AccountAddr, SignedAccountLog};

    use super::*;
    use serde_json::json;

    const KEY: &str = "rust-chat-test";

    #[test]
    fn delivery_config_without_a_file_uses_the_preset() {
        let (config, source) = delivery_config("logos.dev", None).unwrap();
        let config: serde_json::Value = serde_json::from_str(&config).unwrap();
        assert_eq!(config["mode"], "Core");
        assert_eq!(config["preset"], "logos.dev");
        assert_eq!(config["messagingOverrides"]["logLevel"], "ERROR");
        assert_eq!(config["messagingOverrides"]["pluginKadDiscovery"], false);
        assert_eq!(source, "preset logos.dev");
    }

    #[test]
    fn delivery_config_file_takes_precedence_over_the_preset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delivery.json");
        let file = r#"{"mode":"Core","messagingOverrides":{"cluster-id":42,"entry-node":["/ip4/127.0.0.1/tcp/30303/p2p/16Uiu2"]}}"#;
        std::fs::write(&path, file).unwrap();
        let path = path.to_str().unwrap();

        let (config, source) = delivery_config("logos.test", Some(path)).unwrap();
        let config: serde_json::Value = serde_json::from_str(&config).unwrap();
        assert_eq!(
            config,
            serde_json::from_str::<serde_json::Value>(file).unwrap()
        );
        assert_eq!(source, format!("config file {path}"));
    }

    #[test]
    fn delivery_config_file_must_hold_a_json_object() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        let invalid = dir.path().join("invalid.json");
        let array = dir.path().join("array.json");
        std::fs::write(&invalid, "{ not json").unwrap();
        std::fs::write(&array, "[1, 2]").unwrap();

        for path in [&missing, &invalid, &array] {
            let err = delivery_config("logos.test", Some(path.to_str().unwrap())).unwrap_err();
            assert!(err.starts_with(DELIVERY_CONFIG_PATH_ENV), "{err}");
        }
    }

    #[test]
    fn registry_url_falls_back_to_devnet() {
        assert_eq!(registry_url(None), DEFAULT_REGISTRY_URL);
        assert_eq!(
            registry_url(Some("https://kc.example.org".into())),
            "https://kc.example.org"
        );
    }

    /// One registry that every launch reads and publishes to.
    #[derive(Clone, Default)]
    struct Registry(Arc<Mutex<HashMap<AccountAddr, SignedAccountLog>>>);

    impl AccountProvider for Registry {
        type Error = String;
        fn fetch(&self, addr: &AccountAddr) -> Result<Option<SignedAccountLog>, String> {
            Ok(self.0.lock().unwrap().get(addr).cloned())
        }
    }

    impl AccountPublisher for Registry {
        type Error = String;
        fn publish(&mut self, addr: &AccountAddr, log: &SignedAccountLog) -> Result<(), String> {
            log.verify(addr).map_err(|e| e.to_string())?;
            self.0.lock().unwrap().insert(addr.clone(), log.clone());
            Ok(())
        }
    }

    /// A registry that cannot be reached.
    #[derive(Clone)]
    struct Unreachable;

    impl AccountProvider for Unreachable {
        type Error = String;
        fn fetch(&self, _: &AccountAddr) -> Result<Option<SignedAccountLog>, String> {
            Err("unreachable".into())
        }
    }

    impl AccountPublisher for Unreachable {
        type Error = String;
        fn publish(&mut self, _: &AccountAddr, _: &SignedAccountLog) -> Result<(), String> {
            Err("unreachable".into())
        }
    }

    fn chat_signers(
        registry: &Registry,
        addr: &AccountAddr,
    ) -> (Vec<Ed25519VerifyingKey>, Vec<Ed25519VerifyingKey>) {
        let log = registry.fetch(addr).unwrap().unwrap().verify(addr).unwrap();
        (log.chat_signers(), log.revoked_chat_signers())
    }

    #[test]
    fn a_restart_keeps_the_account_and_replaces_its_installation() {
        let dir = tempfile::tempdir().unwrap();
        let chat_db = persistence::open(&dir.path().join("chat.db"), KEY).unwrap();
        let registry = Registry::default();

        let mut first = start_installation(&chat_db, registry.clone()).unwrap();
        let addr = first.account.addr();
        first
            .account
            .update()
            .set_display_name("Saro")
            .publish()
            .unwrap();
        let (endorsed, revoked) = chat_signers(&registry, &addr);
        assert_eq!((endorsed.len(), revoked.len()), (1, 0));

        let second = start_installation(&chat_db, registry.clone()).unwrap();

        assert_eq!(second.account.addr(), addr);
        assert_eq!(second.installation.account(), &addr);
        assert_eq!(second.name, "Saro");
        let (now_endorsed, now_revoked) = chat_signers(&registry, &addr);
        assert_eq!(now_revoked, endorsed);
        assert_eq!(now_endorsed.len(), 1);
        assert_ne!(now_endorsed, endorsed);

        // The log now holds a revoke, and the next one still names the right entry.
        start_installation(&chat_db, registry.clone()).unwrap();
        let (last_endorsed, last_revoked) = chat_signers(&registry, &addr);
        assert_eq!(last_revoked, [endorsed, now_endorsed].concat());
        assert_eq!(last_endorsed.len(), 1);
        assert!(!last_revoked.contains(&last_endorsed[0]));
    }

    #[test]
    fn a_launch_that_cannot_publish_keeps_the_account_it_made() {
        let dir = tempfile::tempdir().unwrap();
        let chat_db = persistence::open(&dir.path().join("chat.db"), KEY).unwrap();

        assert!(start_installation(&chat_db, Unreachable).is_err());
        let seed = persistence::account_seed(&chat_db).unwrap().expect("kept");

        let start = start_installation(&chat_db, Registry::default()).unwrap();
        let kept = AccountAddr::from(&Ed25519SigningKey::from_seed(&seed).verifying_key());
        assert_eq!(start.account.addr(), kept);
    }

    fn direct_chat(chat_id: &str) -> ChatSession {
        ChatSession {
            chat_id: chat_id.into(),
            nickname: None,
            kind: ConversationKind::Direct,
            name: None,
            description: None,
            protocol: None,
            peer: None,
            messages: Vec::new(),
            older_messages: 0,
            history_only: false,
        }
    }

    #[test]
    fn recorded_messages_read_back_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        let mut d = Display {
            chat_db: Some(persistence::open(&path, KEY).unwrap()),
            ..Display::default()
        };
        d.state
            .chats
            .insert("convo-1".into(), direct_chat("convo-1"));
        record_message(
            &mut d,
            chat_message("convo-1", Direction::Sent, 1, b"hi raya"),
            true,
        )
        .unwrap();
        let received = message_store::Message {
            sender_account: Some("raya-account".into()),
            sender_installation: Some("raya-device".into()),
            ..chat_message("convo-1", Direction::Received, 2, b"hi saro")
        };
        record_message(&mut d, received, false).unwrap();
        drop(d);

        let state = persistence::load_state(&persistence::open(&path, KEY).unwrap()).unwrap();

        let read_back: Vec<_> = state.chats["convo-1"]
            .messages
            .iter()
            .map(|m| {
                (
                    m.from_self,
                    m.content.as_str(),
                    m.timestamp_ms,
                    m.sender.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            read_back,
            [
                (true, "hi raya", 1, None),
                (false, "hi saro", 2, Some("raya-account")),
            ]
        );
    }

    #[test]
    fn a_sent_message_is_marked_delivered_once_and_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        let mut d = Display {
            chat_db: Some(persistence::open(&path, KEY).unwrap()),
            ..Display::default()
        };
        d.state
            .chats
            .insert("convo-1".into(), direct_chat("convo-1"));
        let sent = message_store::Message {
            message_id: Some("msg-1".into()),
            ..chat_message("convo-1", Direction::Sent, 1, b"hi raya")
        };
        record_message(&mut d, sent, true).unwrap();

        assert!(!mark_delivered(&mut d, "convo-1", "a-commit"));
        assert!(mark_delivered(&mut d, "convo-1", "msg-1"));
        assert!(!mark_delivered(&mut d, "convo-1", "msg-1"));
        assert!(d.state.chats["convo-1"].messages[0].delivered);
        drop(d);

        let state = persistence::load_state(&persistence::open(&path, KEY).unwrap()).unwrap();
        let message = &state.chats["convo-1"].messages[0];
        assert_eq!(message.message_id.as_deref(), Some("msg-1"));
        assert!(message.delivered);
    }

    #[test]
    fn debug_data_names_the_account_of_each_known_signer() {
        let mut data: DebugData = serde_json::from_str(
            r#"{"epoch": 4, "members": [{"signer": "aa", "sync": "synced"}, {"signer": "bb", "sync": "unconfirmed"}]}"#,
        )
        .unwrap();
        name_accounts(&mut data, &[("aa".into(), "raya".into())]);
        assert_eq!(
            serde_json::Value::Object(data),
            serde_json::json!({"epoch": 4, "members": [
                {"signer": "aa", "sync": "synced", "account": "raya"},
                {"signer": "bb", "sync": "unconfirmed"},
            ]})
        );
    }

    #[test]
    fn a_history_only_group_invited_back_is_live() {
        const CONVO: &str = "history-only-group";
        with_display_mut(|d| {
            d.state.chats.insert(
                CONVO.into(),
                ChatSession {
                    kind: ConversationKind::Group,
                    history_only: true,
                    ..direct_chat(CONVO)
                },
            )
        });

        record_conversation_started(CONVO, ConversationKind::Group);

        assert_eq!(
            with_display(|d| d.state.chats.get(CONVO).map(|s| s.history_only)),
            Some(false)
        );
    }

    #[test]
    fn a_direct_conversation_reports_the_peer_its_first_message_came_from() {
        const CONVO: &str = "incoming-direct";
        with_display_mut(|d| d.state.chats.insert(CONVO.into(), direct_chat(CONVO)));

        record_message_received(CONVO, b"hi saro", "raya-account", "raya-device");

        let peer = list_conversations()
            .into_iter()
            .find(|c| c.convo_id == CONVO)
            .and_then(|c| c.peer);
        assert_eq!(peer.as_deref(), Some("raya-account"));
    }

    #[test]
    fn only_a_delivery_that_never_started_is_retried() {
        with_display_mut(|d| {
            d.delivery_state = DeliveryState::initialising();
            set_delivery_state(d, DeliveryStateKind::Error, "createNode failed");
        });

        assert!(claim_delivery_retry());
        assert_eq!(
            with_display(|d| d.delivery_state.state),
            DeliveryStateKind::Initialising
        );
        assert!(
            !claim_delivery_retry(),
            "a retry in flight is not claimed twice"
        );

        with_display_mut(|d| {
            d.delivery_state.started = true;
            set_delivery_state(d, DeliveryStateKind::Error, "connection lost");
        });
        assert!(
            !claim_delivery_retry(),
            "a started node reconnects on its own"
        );
    }

    fn display_starting() -> Display {
        Display {
            delivery_state: DeliveryState {
                starting: true,
                ..DeliveryState::initialising()
            },
            ..Display::default()
        }
    }

    #[test]
    fn online_comes_with_the_node_started() {
        let mut d = display_starting();

        record_node_started(&mut d, true, "");

        assert_eq!(d.delivery_state.state, DeliveryStateKind::Online);
        assert!(d.delivery_state.started);
        assert!(!d.delivery_state.starting);
    }

    #[test]
    fn a_failed_start_is_an_error_before_the_node_started() {
        let mut d = display_starting();

        record_node_started(&mut d, false, "relay unavailable");

        assert_eq!(
            (d.delivery_state.state, d.delivery_state.detail.as_str()),
            (
                DeliveryStateKind::Error,
                "delivery_module.start failed: relay unavailable"
            )
        );
        assert!(!d.delivery_state.started, "so the next init retries it");
    }

    #[test]
    fn a_start_this_init_does_not_wait_for_is_ignored() {
        let mut d = Display {
            delivery_state: DeliveryState::initialising(),
            ..Display::default()
        };
        record_node_started(&mut d, true, "");
        assert_eq!(d.delivery_state.state, DeliveryStateKind::Initialising);

        d.delivery_state.starting = true;
        record_node_started(&mut d, true, "");
        record_node_started(&mut d, false, "another consumer's start failed");
        assert_eq!(d.delivery_state.state, DeliveryStateKind::Online);
    }

    #[test]
    fn a_change_of_state_keeps_the_availability_and_the_other_way_round() {
        let availability = Availability::new(
            &json!({"available": false, "reason": "rate_limit_pending"}),
            &json!({"available": true}),
        );
        let mut d = display_starting();
        set_availability(&mut d, availability.clone());
        assert_eq!(d.delivery_state.state, DeliveryStateKind::Initialising);

        record_node_started(&mut d, true, "");
        assert_eq!(d.delivery_state.state, DeliveryStateKind::Online);
        assert_eq!(d.delivery_state.availability, availability);
    }

    #[test]
    fn an_availability_that_is_no_object_reads_as_unknown() {
        assert_eq!(
            Availability::new(&json!(null), &json!("yes")),
            Availability::default()
        );
    }
}
