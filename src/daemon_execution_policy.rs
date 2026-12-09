//! Shared decisions of the Unix and Windows compiler execution handlers once
//! a client has committed an invocation.
//!
//! A committed invocation that the daemon cannot finish goes back to the
//! client while nothing reached its output streams: a cache or daemon failure
//! is never a build failure when a rerun cannot show Cargo anything twice.

use kache_protocol::execution::ExecutionReply;

/// The terminal reply for a compile whose worker returned an error: a
/// pipeline error (this fork's drain lets an accepted compile finish, so a
/// drain never comes here). The worker has returned, so nothing it started
/// still runs (upstream's `worker_finished` is always true here).
///
/// The client may compile locally ([`ExecutionReply::Fallback`]) when nothing
/// reached its output streams. Otherwise a retry could repeat diagnostics.
/// A hand-back is logged as a warning: the client says it only at debug, and
/// a daemon fault that recurs would otherwise double each compile unseen.
pub(super) fn unfinished_reply(output_written: bool, reason: String) -> ExecutionReply {
    if output_written {
        ExecutionReply::Failed { message: reason }
    } else {
        tracing::warn!(%reason, "handing a compile back to its client: the pipeline failed before any output");
        ExecutionReply::Fallback { reason }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_compile_returns_to_the_client_only_when_nothing_was_shown() {
        match unfinished_reply(true, "pipeline failed".into()) {
            ExecutionReply::Failed { message } => assert_eq!(message, "pipeline failed"),
            reply => panic!("{reply:?}"),
        }
        match unfinished_reply(false, "pipeline failed".into()) {
            ExecutionReply::Fallback { reason } => assert_eq!(reason, "pipeline failed"),
            reply => panic!("{reply:?}"),
        }
    }
}
