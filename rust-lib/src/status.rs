//! The wire form of libchat's `ConvoStatus`.

use logos_generic_chat::ConvoStatus;

/// The status `get_conversation_status` returns and `conversation_status_changed`
/// carries.
pub(crate) fn status_str(status: ConvoStatus) -> &'static str {
    match status {
        ConvoStatus::Healthy => "healthy",
        ConvoStatus::Paused => "paused",
        ConvoStatus::NeedsRepair => "needs_repair",
        ConvoStatus::Closed => "closed",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_are_snake_case_on_the_wire() {
        assert_eq!(status_str(ConvoStatus::Healthy), "healthy");
        assert_eq!(status_str(ConvoStatus::Paused), "paused");
        assert_eq!(status_str(ConvoStatus::NeedsRepair), "needs_repair");
        assert_eq!(status_str(ConvoStatus::Closed), "closed");
    }
}
