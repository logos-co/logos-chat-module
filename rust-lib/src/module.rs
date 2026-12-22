//! Singleton module state plus pure helpers.
//!
//! State is split across two independent locks so the fast read methods never
//! wait on slow libchat work:
//! * [`ModuleHandle`] (the [`module`] singleton) guards the [`Client`] and the
//!   background worker handles. The outbound calls (create/send) take this lock
//!   for the libchat crypto; they run on the dispatch thread and return without
//!   blocking on the network (publish is async).
//! * [`with_display`]/[`with_display_mut`] guard the display history
//!   ([`Display`]): the conversation log and `chat.db` behind it, delivery
//!   state, and cached address. The read methods
//!   (`get_messages`/`list_conversations`/`status`/`get_address`) lock only
//!   this, so they return promptly even while the client lock is held for a
//!   long send.
//!
//! A mutation locks the client (for the libchat call) then the display (to
//! record the result) — never the reverse — so the two locks can't deadlock.
//! Inbound decryption runs inside the client's own worker; the event consumer
//! takes only the display lock to record the result, so it never waits on the
//! client lock either.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use components::{CachedAuth, HttpAuthClient};
use logos_account::Account;
use logos_generic_chat::{ChatClient, ContactRegistry, SqliteStore};
use rusqlite::Connection;

use crate::delivery::{SdkDelivery, SdkPublisher, Subscribes};
use crate::names::Names;
use crate::persistence::AppState;

/// The chat client as this module configures it: an installation of the
/// account kept in `chat.db`, the delivery_module-backed [`SdkDelivery`]
/// transport, the devnet contact registry and account logs, and an in-memory
/// store. Its conversations last one session (see
/// [`LIBCHAT_PERSISTENCE_ENABLED`]).
pub(crate) type Client =
    ChatClient<SdkDelivery, ContactRegistry<SdkPublisher>, CachedAuth<HttpAuthClient>, SqliteStore>;

/// Whether libchat's state persists across restarts. Off: the installation and
/// MLS/crypto state are ephemeral. DirectV1 has no reload path in libchat yet
/// (a DirectV1 conversation's MLS state is never reloaded), so persisting would
/// strand crypto state a restart can't resume. The SQLCipher store
/// (`identity.db`) is kept behind this switch; flip it on once libchat can
/// reload DirectV1 state. The module's own state in `chat.db` persists
/// regardless, so a conversation from a previous session reads back as history
/// only.
pub(crate) const LIBCHAT_PERSISTENCE_ENABLED: bool = false;

// ── Delivery state ──────────────────────────────────────────────────────────

/// `Initialising` covers the gap between a successful init and delivery
/// reporting its node started (see `actions::start_delivery_bootstrap`), at
/// which point we report `Online` — distinct from `Stopped`, which means not
/// initialised. `Offline` is a started node that delivery reports
/// `Disconnected`, and it still takes calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeliveryStateKind {
    Initialising,
    Online,
    Offline,
    Error,
    Stopped,
}

impl DeliveryStateKind {
    /// Lowercase wire form — the `delivery_state` value carried by the
    /// `delivery_state_changed` event and the `Status` record.
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryStateKind::Initialising => "initialising",
            DeliveryStateKind::Online => "online",
            DeliveryStateKind::Offline => "offline",
            DeliveryStateKind::Error => "error",
            DeliveryStateKind::Stopped => "stopped",
        }
    }
}

/// Mirrors the payload of the `delivery_state_changed` event and the same
/// fields in `status`, except `starting` and `started`, which only this module
/// reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveryState {
    pub state: DeliveryStateKind,
    pub detail: String,
    /// This init dispatched `start` and waits for delivery's `nodeStarted`.
    pub starting: bool,
    /// This init's bootstrap started the node, so connectivity is this module's.
    pub started: bool,
    /// The node already existed and was not created by this process with its
    /// preset, so it keeps whatever settings it was created with.
    pub adopted: bool,
    pub availability: Availability,
}

/// Whether delivery can send and receive, as delivery_module's
/// `connectionStateChanged` and `getConnectionState` describe it. This module
/// passes the two objects on unread; both are empty until the first report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Availability {
    pub send: serde_json::Map<String, serde_json::Value>,
    pub receive: serde_json::Map<String, serde_json::Value>,
}

impl Availability {
    pub fn new(send: &serde_json::Value, receive: &serde_json::Value) -> Self {
        Self {
            send: send.as_object().cloned().unwrap_or_default(),
            receive: receive.as_object().cloned().unwrap_or_default(),
        }
    }
}

impl DeliveryState {
    pub fn initialising() -> Self {
        Self {
            state: DeliveryStateKind::Initialising,
            detail: String::new(),
            starting: false,
            started: false,
            adopted: false,
            availability: Availability::default(),
        }
    }

    pub fn stopped() -> Self {
        Self {
            state: DeliveryStateKind::Stopped,
            detail: String::new(),
            starting: false,
            started: false,
            adopted: false,
            availability: Availability::default(),
        }
    }
}

// ── ModuleState (client lock) ──────────────────────────────────────────────────

pub(crate) struct ModuleState {
    pub client: Client,
    /// The account kept in `chat.db`, which `set_display_name` publishes under.
    pub account: Account<HttpAuthClient>,
    /// Signal flag for the inbound bridge worker. The worker observes this between
    /// poll iterations so shutdown() bounds wait time at one poll period.
    pub inbound_stop: Arc<AtomicBool>,
    /// Inbound bridge worker handle (delivery_module events → client, connection
    /// state, subscription forwarding). `Option` so `shutdown()` can `take()` it
    /// before `join`-ing while still under the module mutex.
    pub inbound_thread: Option<JoinHandle<()>>,
    /// Event consumer worker handle. Drains the client's `Receiver<Event>`; it
    /// exits once the client is dropped and the event sender disconnects.
    pub event_thread: Option<JoinHandle<()>>,
    /// The subscriptions delivery_module has not answered, which the event
    /// consumer waits on; `shutdown()` closes them before joining it.
    pub subscribes: Subscribes,
    /// Display-name worker handle. It exits once `Display::names` is reset,
    /// after at most the registry read in flight.
    pub names_thread: Option<JoinHandle<()>>,
}

/// Unreachable under `panic = "abort"` — the process dies before a
/// poisoning panic can return.
#[derive(Debug)]
pub(crate) struct LockPoisoned;

pub(crate) struct ModuleHandle {
    inner: Mutex<Option<ModuleState>>,
}

impl ModuleHandle {
    const fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    pub(crate) fn with_state_mut<R>(
        &self,
        f: impl FnOnce(&mut ModuleState) -> R,
    ) -> Result<Option<R>, LockPoisoned> {
        let mut guard = self.inner.lock().map_err(|_| LockPoisoned)?;
        Ok(guard.as_mut().map(f))
    }

    /// Install a fresh state via `f`. No-op if one is already installed.
    pub(crate) fn install_with<E>(
        &self,
        f: impl FnOnce() -> Result<ModuleState, E>,
    ) -> Result<Result<InstallOutcome, E>, LockPoisoned> {
        let mut guard = self.inner.lock().map_err(|_| LockPoisoned)?;
        if guard.is_some() {
            return Ok(Ok(InstallOutcome::AlreadyInstalled));
        }
        match f() {
            Ok(state) => {
                *guard = Some(state);
                Ok(Ok(InstallOutcome::Installed))
            }
            Err(e) => Ok(Err(e)),
        }
    }

    pub(crate) fn take(&self) -> Result<Option<ModuleState>, LockPoisoned> {
        let mut guard = self.inner.lock().map_err(|_| LockPoisoned)?;
        Ok(guard.take())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InstallOutcome {
    Installed,
    AlreadyInstalled,
}

static MODULE: OnceLock<ModuleHandle> = OnceLock::new();

pub(crate) fn module() -> &'static ModuleHandle {
    MODULE.get_or_init(ModuleHandle::new)
}

// ── Display (display lock) ──────────────────────────────────────────────────

/// Everything the read methods need, behind its own lock so they never wait on
/// the client lock. Populated by `actions::initialize`, mutated after each
/// libchat op (and by the client-free mutators), reset on shutdown.
pub(crate) struct Display {
    pub state: AppState,
    /// `chat.db`, which holds `state` and the messages (see `persistence`).
    /// `None` until `actions::initialize` opens it.
    pub chat_db: Option<Connection>,
    pub delivery_state: DeliveryState,
    /// The account's address (libchat `ChatClient::addr`), cached so
    /// `get_address` needn't touch the client. A peer needs this value to open a
    /// DirectV1 conversation with this account.
    pub address: String,
    /// The account's own name, as its log last published it, so the account's
    /// own address is never read back from the registry.
    pub own_name: String,
    pub names: Names,
}

impl Default for Display {
    fn default() -> Self {
        Self {
            state: AppState::default(),
            chat_db: None,
            delivery_state: DeliveryState::stopped(),
            address: String::new(),
            own_name: String::new(),
            names: Names::default(),
        }
    }
}

static DISPLAY: OnceLock<Mutex<Display>> = OnceLock::new();

fn display() -> &'static Mutex<Display> {
    DISPLAY.get_or_init(|| Mutex::new(Display::default()))
}

/// Read the display state. `panic = "abort"` makes lock poisoning unreachable;
/// the `into_inner` recovery is a belt-and-braces no-op rather than a panic.
pub(crate) fn with_display<R>(f: impl FnOnce(&Display) -> R) -> R {
    let guard = display().lock().unwrap_or_else(|e| e.into_inner());
    f(&guard)
}

/// Mutate the display state. See [`with_display`] on poisoning.
pub(crate) fn with_display_mut<R>(f: impl FnOnce(&mut Display) -> R) -> R {
    let mut guard = display().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

// ── Pure helpers ──────────────────────────────────────────────────────────────

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Short label derived from a `chat_id` — its first 8 characters, used as a
/// fallback when no nickname is set and as the `peer_label` on
/// `ConversationCreated` events. Slices on a char boundary so a future
/// non-ASCII id can't panic (which, under `panic = "abort"`, would abort the
/// host process).
pub(crate) fn short_label(chat_id: &str) -> &str {
    let end = chat_id
        .char_indices()
        .nth(8)
        .map_or(chat_id.len(), |(i, _)| i);
    &chat_id[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    // Pins the lowercase wire format consumers parse against.
    #[test]
    fn delivery_state_kind_is_lowercase_on_the_wire() {
        assert_eq!(DeliveryStateKind::Initialising.as_str(), "initialising");
        assert_eq!(DeliveryStateKind::Online.as_str(), "online");
        assert_eq!(DeliveryStateKind::Offline.as_str(), "offline");
        assert_eq!(DeliveryStateKind::Error.as_str(), "error");
        assert_eq!(DeliveryStateKind::Stopped.as_str(), "stopped");
    }
}
