//! The order in which compiles held back by the memory gate go on.
//!
//! Each of them keeps a ticket in a queue of its own under
//! `scheduler/memory/`, built like the slot queue ([`queue`]) but apart from
//! it: a compile that waits for memory takes no slot, so it must not stand
//! before the ones that wait for slots. The ticket's `need` is the compile's
//! expected peak in MiB. Every decision runs under this queue's lock and
//! leaves the admitted compile's record before it lets go, so two compiles
//! never both take the room one reading shows.
//!
//! The first compile in the line keeps its place: a later one goes on only
//! into room the first would not need. Two kinds pass it:
//!
//! - one that fits in a single permit slot, which holds back nothing the
//!   first one waits for;
//! - any that fits, while even the end of every compile that runs now would
//!   not make room for the first one. Something else holds the memory then,
//!   and keeping room free would only stop the machine's work.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use super::admission::{self, Admission, Survey};
use super::pressure::{self, MemoryReading};
use super::queue;

/// How often a compile the gate holds back looks again.
const GATE_POLL: Duration = Duration::from_millis(100);
/// How often it takes the line's lock while the machine has no room for it
/// whatever the others take: often enough to stay in the line
/// ([`queue::STALE_AFTER`]).
const LINE_REFRESH: Duration = Duration::from_millis(500);
const MIB: u64 = 1024 * 1024;

fn line_dir(root: &Path) -> PathBuf {
    root.join("memory")
}

/// The memory gate for one compile: see [`pressure`].
pub(super) struct MemoryGate<'a> {
    root: &'a Path,
    pool_size: u32,
    expected: u64,
    /// Whether `expected` is the compile's measured peak.
    measured: bool,
    /// The compile's place in the line, `None` for one that does not wait.
    rank: Option<u64>,
    looked: Option<Instant>,
    queued: Option<Instant>,
    ticket: Option<queue::Ticket>,
    admission: Option<Admission>,
}

impl<'a> MemoryGate<'a> {
    /// The gate for a compile that waits, at `rank` in the line.
    pub(super) fn new(
        root: &'a Path,
        pool_size: u32,
        expected: u64,
        measured: bool,
        rank: u64,
    ) -> Self {
        Self {
            rank: Some(rank),
            ..Self::at_once(root, pool_size, expected, measured)
        }
    }

    /// The gate for a compile that does something else when it is not
    /// admitted at once. It stands behind the whole line and leaves no
    /// ticket.
    pub(super) fn at_once(root: &'a Path, pool_size: u32, expected: u64, measured: bool) -> Self {
        Self {
            root,
            pool_size,
            expected,
            measured,
            rank: None,
            looked: None,
            queued: None,
            ticket: None,
            admission: None,
        }
    }

    /// Whether the compile may take its slots now. From a yes on it counts
    /// as running, until [`Self::withdraw`] or the end of what
    /// [`Self::take_admission`] returned.
    pub(super) fn admits(&mut self) -> bool {
        if self.admission.is_some() {
            return true;
        }
        let now = Instant::now();
        if self
            .looked
            .is_some_and(|last| now.saturating_duration_since(last) < GATE_POLL)
        {
            return false;
        }
        let admits = self.decide(now);
        self.looked = (!admits).then_some(now);
        admits
    }

    /// Stop counting a compile that found no slots.
    pub(super) fn withdraw(&mut self) {
        self.admission = None;
    }

    /// The record of the admitted compile, `None` when the policy is off.
    pub(super) fn take_admission(&mut self) -> Option<Admission> {
        self.admission.take()
    }

    fn decide(&mut self, now: Instant) -> bool {
        let Some(reading) = pressure::memory_now() else {
            if pressure::enabled() {
                self.record();
            }
            return true;
        };
        let room = pressure::fits(reading, 0, self.expected, self.measured);
        let fresh = self
            .queued
            .is_some_and(|last| now.saturating_duration_since(last) < LINE_REFRESH);
        if !room && fresh {
            return false;
        }
        let line = line_dir(self.root);
        let lock = fs::create_dir_all(&line)
            .map_err(anyhow::Error::from)
            .and_then(|()| queue::lock(&line, queue::LOCK_WAIT));
        match lock {
            Ok(Some(_lock)) => self.decide_in_line(reading, &line, now),
            Ok(None) => self.decide_alone(reading),
            Err(error) => {
                tracing::debug!("memory line unusable ({error:#}); admitting out of order");
                self.decide_alone(reading)
            }
        }
    }

    /// Without the line, as if no other compile waited.
    fn decide_alone(&mut self, reading: MemoryReading) -> bool {
        let survey = admission::survey(self.root, SystemTime::now());
        let admits = self.fits(reading, &survey, 0) || self.alone(&survey);
        if admits {
            self.record();
        }
        admits
    }

    /// Call under the line's lock.
    fn decide_in_line(&mut self, reading: MemoryReading, line: &Path, now: Instant) -> bool {
        let time = SystemTime::now();
        let survey = admission::survey(self.root, time);
        let small = self.expected <= super::slot_bytes(Some(reading.total), self.pool_size.max(1));
        let ahead = if small {
            None
        } else {
            self.first_ahead(line, time)
                .filter(|&first| can_be_let_in(reading, &survey, first))
        };
        let admits = self.fits(reading, &survey, ahead.unwrap_or(0)) || self.alone(&survey);
        if admits {
            self.record();
            if let Some(ticket) = self.ticket.take() {
                ticket.admitted();
            }
            self.queued = None;
        } else {
            self.keep_place(line, time);
            self.queued = Some(now);
        }
        admits
    }

    /// Whether the compile fits beside those running and `kept` bytes more.
    fn fits(&self, reading: MemoryReading, survey: &Survey, kept: u64) -> bool {
        let pending = survey.pending.saturating_add(kept);
        let measured = self.measured && !survey.guessed;
        pressure::fits(reading, pending, self.expected, measured)
    }

    /// Whether no other compile runs: one always may, whatever the memory.
    fn alone(&self, survey: &Survey) -> bool {
        !survey.running && !super::others_compiling(self.root)
    }

    /// The expected peak of the first compile in the line before this one.
    fn first_ahead(&self, line: &Path, now: SystemTime) -> Option<u64> {
        let queued = queue::list(line).ok()?;
        let me = self
            .ticket
            .as_ref()
            .map(|ticket| ticket.entry().id.as_str());
        queued
            .iter()
            .take_while(|entry| Some(entry.id.as_str()) != me)
            .take_while(|entry| self.rank.is_none_or(|rank| entry.rank <= rank))
            .find(|entry| queue::ready(line, entry, now))
            .map(|entry| u64::from(entry.need).saturating_mul(MIB))
    }

    fn keep_place(&mut self, line: &Path, now: SystemTime) {
        let Some(rank) = self.rank else {
            return;
        };
        let need = u32::try_from(self.expected.div_ceil(MIB))
            .unwrap_or(u32::MAX)
            .max(1);
        let kept = match &mut self.ticket {
            Some(ticket) => ticket.refresh(rank, need, now).map(|_| ()),
            None => {
                let priority = super::priority::current();
                let entry = queue::Entry::new(rank, queue::Kind::Compile, need, priority);
                queue::Ticket::create(line, entry, now).map(|ticket| self.ticket = Some(ticket))
            }
        };
        if let Err(error) = kept {
            tracing::debug!("no place in the memory line: {error:#}");
        }
    }

    fn record(&mut self) {
        self.admission = Admission::record(self.root, self.expected, self.measured);
    }
}

/// Whether a compile of `expected` bytes would fit once every compile that
/// runs now has ended.
fn can_be_let_in(reading: MemoryReading, survey: &Survey, expected: u64) -> bool {
    let ended = MemoryReading {
        available: reading
            .available
            .saturating_add(survey.held)
            .min(reading.total),
        ..reading
    };
    pressure::fits(ended, 0, expected, false)
}

#[cfg(test)]
#[path = "memory_line_tests.rs"]
mod tests;
