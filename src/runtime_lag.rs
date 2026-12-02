//! Says when the daemon's async runtime answered late.
//!
//! A client hands a compile to the daemon and gives up after a few seconds
//! when no answer comes; every client then compiles locally for half a
//! minute. A runtime whose workers are held up, by blocking calls in a
//! handler or by the machine (reclaim, a slow disk), shows nowhere in the
//! daemon's log: the stalled tasks cannot log, and the long index writes the
//! log does show may run on the blocking pool, whose threads carry the same
//! name as a runtime worker's. This task asks the runtime for a short sleep
//! and says how late the answer was, so a stall has a start, a length and
//! the work then in flight beside it.

use std::time::{Duration, Instant};

/// How often the runtime is asked for its answer.
pub(crate) const PERIOD: Duration = Duration::from_millis(100);

/// How late an answer must be to be reported. A hand-off waits seconds, so
/// anything near half a second is a stall worth a line.
pub(crate) const REPORT_LATE: Duration = Duration::from_millis(500);

/// Sleep `period` forever and call `report` with how much later than that the
/// runtime woke this task, whenever it is `late` or more. One late wake-up is
/// one report, however many ticks it spans.
pub(crate) async fn watch(period: Duration, late: Duration, report: impl Fn(Duration)) {
    loop {
        let asked = Instant::now();
        tokio::time::sleep(period).await;
        let lag = asked.elapsed().saturating_sub(period);
        if lag >= late {
            report(lag);
        }
    }
}

#[cfg(test)]
mod tests;
