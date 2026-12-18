//! Bringing this installation back into a GroupV3 group that needs repair: the
//! status the UI reads, and which of libchat's two re-add calls one "Rejoin"
//! control makes.

use std::time::{Duration, Instant};

use logos_generic_chat::ConvoStatus;

/// How long libchat waits for the Welcome that answers a re-add request (its
/// `READD_WELCOME_WAIT`, which it does not export). Asking the next member any
/// sooner can have two members repair at once, which forks the group again.
pub(crate) const REJOIN_WAIT: Duration = Duration::from_secs(360);

/// The `status` wire form of `ConversationStatus` and
/// `conversation_status_changed`.
pub(crate) fn status_str(status: ConvoStatus) -> &'static str {
    match status {
        ConvoStatus::Healthy => "healthy",
        ConvoStatus::Paused => "paused",
        ConvoStatus::NeedsRepair => "needs_repair",
        ConvoStatus::Closed => "closed",
        _ => "unknown",
    }
}

/// What a `rejoin_group` call does, given when this installation last asked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Ask the member libchat picks; asking again names the same one.
    Request,
    /// The last request went unanswered: ask the next member.
    Retry,
    /// The last request may still be answered, for this long.
    Wait(Duration),
}

pub(crate) fn step(asked_at: Option<Instant>, now: Instant) -> Step {
    match asked_at {
        None => Step::Request,
        Some(_) => match wait_left(asked_at, now) {
            Duration::ZERO => Step::Retry,
            left => Step::Wait(left),
        },
    }
}

/// How long a request sent at `asked_at` may still be answered.
pub(crate) fn wait_left(asked_at: Option<Instant>, now: Instant) -> Duration {
    asked_at.map_or(Duration::ZERO, |at| {
        (at + REJOIN_WAIT).saturating_duration_since(now)
    })
}

/// The `rejoin` wire form of `ConversationStatus`.
pub(crate) fn rejoin_str(asked_at: Option<Instant>, now: Instant) -> &'static str {
    match step(asked_at, now) {
        Step::Request => "none",
        Step::Wait(_) => "waiting",
        Step::Retry => "unanswered",
    }
}

/// The `outcome` of a successful `rejoin_group`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Requested,
    Retried,
    Waiting,
    NoOneToAsk,
}

impl Outcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Outcome::Requested => "requested",
            Outcome::Retried => "retried",
            Outcome::Waiting => "waiting",
            Outcome::NoOneToAsk => "no_one_to_ask",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_call_requests() {
        assert_eq!(step(None, Instant::now()), Step::Request);
    }

    #[test]
    fn waits_while_the_request_may_be_answered() {
        let asked = Instant::now();
        let later = asked + Duration::from_secs(60);
        assert_eq!(
            step(Some(asked), later),
            Step::Wait(REJOIN_WAIT - Duration::from_secs(60))
        );
        assert_eq!(step(Some(asked), asked), Step::Wait(REJOIN_WAIT));
    }

    #[test]
    fn retries_once_the_wait_is_over() {
        let asked = Instant::now();
        assert_eq!(step(Some(asked), asked + REJOIN_WAIT), Step::Retry);
        assert_eq!(step(Some(asked), asked + REJOIN_WAIT * 2), Step::Retry);
    }

    #[test]
    fn nothing_waits_without_a_request() {
        assert_eq!(wait_left(None, Instant::now()), Duration::ZERO);
    }

    #[test]
    fn a_request_is_waiting_then_unanswered() {
        let asked = Instant::now();
        assert_eq!(rejoin_str(None, asked), "none");
        assert_eq!(rejoin_str(Some(asked), asked), "waiting");
        assert_eq!(rejoin_str(Some(asked), asked + REJOIN_WAIT), "unanswered");
    }

    #[test]
    fn statuses_are_snake_case_on_the_wire() {
        assert_eq!(status_str(ConvoStatus::Healthy), "healthy");
        assert_eq!(status_str(ConvoStatus::Paused), "paused");
        assert_eq!(status_str(ConvoStatus::NeedsRepair), "needs_repair");
        assert_eq!(status_str(ConvoStatus::Closed), "closed");
    }

    #[test]
    fn outcomes_are_snake_case_on_the_wire() {
        assert_eq!(Outcome::Requested.as_str(), "requested");
        assert_eq!(Outcome::Retried.as_str(), "retried");
        assert_eq!(Outcome::Waiting.as_str(), "waiting");
        assert_eq!(Outcome::NoOneToAsk.as_str(), "no_one_to_ask");
    }
}
