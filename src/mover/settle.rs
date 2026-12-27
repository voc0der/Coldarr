use std::thread;
use std::time::Instant;

use anyhow::anyhow;

use super::{Entry, Executor, Landing, Runner};
use crate::time::format_duration;

impl<E: Entry, X: Executor<E>> Runner<E, X> {
    /// Waits for `entry`'s move to actually land on the destination's filesystem
    /// before returning, so the next item queued for this same volume doesn't
    /// start writing concurrently with it, and returns the item's own path after
    /// the move (see [`super::RunEntry::landed_path`]). The apps' move APIs return once the
    /// operation is queued, not once the bytes are actually on disk, so this
    /// watches disk usage directly rather than trusting the API response alone -
    /// true regardless of exactly how the app implements the move internally.
    ///
    /// Disk usage looking stable is a hint, never proof: a transfer can plateau
    /// for many seconds - a write-cache flush, the destination's own
    /// housekeeping, a network stall - while genuinely still in progress, and
    /// that plateau looks identical to a finished transfer from disk usage alone.
    /// Every path to "settled" below is therefore gated on the app actually
    /// agreeing before returning; the disk-usage tracker only decides when it's
    /// worth paying for that check, not whether the move is done. A check that
    /// disagrees resets the stability count rather than looping immediately, so a
    /// stalled rescan doesn't get hammered every single interval - unless it says
    /// the move has failed for good, which ends the wait at once.
    pub(super) fn settle(&self, entry: &E) -> anyhow::Result<String> {
        let (title, destination) = (entry.title(), entry.destination());
        let used_bytes = || {
            match (self.options.stat)(destination) {
            Ok(usage) => Ok(usage.used_bytes),
            Err(err) => Err(err.context(format!(
                "move command was accepted, but checking destination {destination} while waiting for {title:?} to land failed"
            ))),
        }
        };

        let mut tracker = SettleTracker::new(used_bytes()?, entry.size_bytes());
        let deadline = Instant::now() + self.options.settle_max_wait;
        let mut last_error = None;
        while Instant::now() < deadline {
            thread::sleep(self.options.settle_check_interval);
            if !tracker.worth_confirming(used_bytes()?, self.options.settle_stable_checks) {
                continue;
            }
            last_error = match self.executor.confirm_landed(entry) {
                Landing::Landed(path) => return Ok(path),
                Landing::Failed(err) => return Err(err),
                Landing::Unconfirmed(err) => Some(err),
            };
        }

        let timeout = format!(
            "move command was accepted, but landing of {title:?} at {destination} could not be confirmed within {}",
            format_duration(self.options.settle_max_wait)
        );
        Err(match last_error {
            Some(err) => err.context(format!("{timeout}: last confirmation failed")),
            None => anyhow!(timeout),
        })
    }
}

/// Decides whether a transfer looks complete from a series of disk usage
/// readings alone, with no knowledge of the app's internal state.
///
/// Usage has to have grown by roughly the item's expected size before a steady
/// reading means the transfer finished - otherwise one that simply hasn't
/// started yet (usage unchanged because nothing has happened) would look
/// identical. But growth also can't tell a finished move that added no
/// measurable usage - the item was already sitting at (or very near) the
/// destination, or landed via a same-volume rename - from one that hasn't
/// started, so readings without enough growth are counted too, and are worth
/// asking the app about just the same.
struct SettleTracker {
    grown_at: u64,
    last_used: u64,
    grown: bool,
    /// Readings in a row that say the same thing: usage holding still once
    /// grown, or not having grown enough yet.
    steady: usize,
}

impl SettleTracker {
    fn new(start_used: u64, item_size_bytes: i64) -> SettleTracker {
        let growth = (item_size_bytes.max(0) as f64 * 0.9) as u64;
        SettleTracker {
            grown_at: start_used.saturating_add(growth),
            last_used: start_used,
            grown: false,
            steady: 0,
        }
    }

    /// Records a new usage reading and returns whether to ask the app now if the
    /// transfer has landed. Having said yes, it starts counting again.
    fn worth_confirming(&mut self, used: u64, target: usize) -> bool {
        let was_grown = self.grown;
        self.grown |= used >= self.grown_at;
        let still = used == self.last_used;
        self.last_used = used;
        if self.grown {
            if !was_grown {
                self.steady = 0;
            }
            self.steady = if still { self.steady + 1 } else { 0 };
        } else {
            self.steady += 1;
        }
        let confirm = self.steady >= target;
        if confirm {
            self.steady = 0;
        }
        confirm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a tracker says about each reading in turn.
    fn readings(start: u64, size: i64, target: usize, readings: &[u64]) -> Vec<bool> {
        let mut tracker = SettleTracker::new(start, size);
        readings
            .iter()
            .map(|used| tracker.worth_confirming(*used, target))
            .collect()
    }

    #[test]
    fn needs_steady_readings_after_growth() {
        // Grown from 190 up, 90% of the item's size.
        assert_eq!(
            readings(100, 100, 2, &[195, 195, 195]),
            [false, false, true]
        );
        assert_eq!(
            readings(0, 100, 3, &[90, 90, 95, 95, 95, 95]),
            [false, false, false, false, false, true],
            "a reading that moved starts the count over"
        );
        // Counting before the growth says nothing about after it.
        assert_eq!(
            readings(0, 100, 3, &[0, 50, 95, 95, 95, 95]),
            [false, false, false, false, false, true]
        );
    }

    #[test]
    fn asks_about_a_move_that_never_shows_in_usage() {
        assert_eq!(
            readings(100, 100, 2, &[100, 100, 100, 101]),
            [false, true, false, true]
        );
    }

    #[test]
    fn a_move_with_no_size_needs_no_growth() {
        assert_eq!(readings(50, 0, 1, &[50]), [true]);
        assert_eq!(readings(50, -5, 2, &[50, 50]), [false, true]);
    }

    #[test]
    fn starts_over_after_asking() {
        assert_eq!(readings(0, 0, 2, &[0, 0, 0, 0]), [false, true, false, true]);
    }
}
