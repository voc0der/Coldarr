use std::collections::{BTreeMap, HashMap};

use jiff::SignedDuration;

use super::{Entry, MoveStatus, RunSnapshot};
use crate::time::Time;

/// Progress through the move plan, excluding any downstream library refresh.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Estimate {
    /// Size-weighted work resolved (including failures), never a claim that an
    /// unconfirmed transfer has finished copying.
    pub percent: u32,
    pub elapsed: SignedDuration,
    pub remaining: SignedDuration,
    pub known: bool,
    pub overdue: bool,
}

/// How long moves have been taking.
#[derive(Clone, Copy, Default)]
struct Pace {
    bytes: f64,
    sized_seconds: f64,
    seconds: f64,
    count: u32,
}

impl Pace {
    fn observe(&mut self, size: i64, seconds: f64) {
        self.seconds += seconds;
        self.count += 1;
        if size > 0 {
            self.bytes += size as f64;
            self.sized_seconds += seconds;
        }
    }

    fn seconds_for(&self, size: i64) -> f64 {
        if size > 0 && self.bytes > 0.0 {
            size as f64 * self.sized_seconds / self.bytes
        } else if self.count > 0 {
            // Missing sizes still take time; use observed time per item instead.
            self.seconds / f64::from(self.count)
        } else {
            0.0
        }
    }
}

impl<E: Entry> RunSnapshot<E> {
    /// Uses successful move sizes and durations from this run. A destination
    /// learns its own pace, falling back to the run's average until it has a
    /// sample. Serial queues add; parallel volumes take the longest queue;
    /// dependent phases add again. No disk reads or requests are made when the UI
    /// polls this snapshot.
    pub fn estimate(&self, now: Time) -> Estimate {
        let end = if self.done { self.finished } else { now };
        let mut estimate = Estimate::default();
        if !self.started.is_zero() {
            estimate.elapsed = end.since(self.started).max(SignedDuration::ZERO);
        }
        if self.done {
            estimate.percent = 100;
            estimate.known = true;
            return estimate;
        }

        let mut overall = Pace::default();
        let mut by_volume: HashMap<&str, Pace> = HashMap::new();
        let mut sizes = Vec::new();
        for e in &self.entries {
            let size = e.entry.size_bytes();
            if size > 0 {
                sizes.push(size as f64);
            }
            // Rejections and skipped prerequisites must not look like fast copies.
            if e.status != MoveStatus::Done || e.started.is_zero() || e.finished <= e.started {
                continue;
            }
            let seconds = e.finished.since(e.started).as_secs_f64();
            overall.observe(size, seconds);
            by_volume
                .entry(&e.volume)
                .or_default()
                .observe(size, seconds);
        }

        // Assign unknown-size items the average planned size for percentage only;
        // an entirely unsized plan naturally falls back to item-count progress.
        let unknown_weight = if sizes.is_empty() {
            1.0
        } else {
            sizes.iter().sum::<f64>() / sizes.len() as f64
        };
        let mut total_weight = 0.0;
        let mut resolved_weight = 0.0;
        // Seconds left in each phase's queues.
        let mut queues: BTreeMap<usize, HashMap<&str, f64>> = BTreeMap::new();
        estimate.known = overall.count > 0;
        for e in &self.entries {
            let size = e.entry.size_bytes();
            let weight = if size > 0 {
                size as f64
            } else {
                unknown_weight
            };
            total_weight += weight;
            if matches!(e.status, MoveStatus::Done | MoveStatus::Failed) {
                resolved_weight += weight;
                continue;
            }

            let pace = by_volume.get(e.volume.as_str()).unwrap_or(&overall);
            let mut seconds = pace.seconds_for(size);
            if seconds <= 0.0 {
                estimate.known = false;
                continue;
            }
            if e.status == MoveStatus::Moving && !e.started.is_zero() {
                seconds -= now.since(e.started).as_secs_f64().max(0.0);
                if seconds <= 0.0 {
                    // A slow or stalled transfer has outlived the available
                    // evidence. Wait for a fresh sample instead of promising zero
                    // seconds left.
                    estimate.overdue = true;
                    estimate.known = false;
                }
            }
            let queue = queues.entry(e.entry.phase()).or_default();
            *queue.entry(&e.volume).or_default() += seconds.max(0.0);
        }
        if total_weight > 0.0 {
            estimate.percent = ((100.0 * resolved_weight / total_weight) as u32).min(99);
        }
        if estimate.known {
            let remaining: f64 = queues
                .values()
                .map(|volumes| volumes.values().copied().fold(0.0, f64::max))
                .sum();
            // Capped at a century, so even implausible sizes stay a duration.
            let capped = remaining.ceil().min(100.0 * 365.25 * 86400.0);
            estimate.remaining = SignedDuration::from_secs(capped as i64);
        }
        estimate
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::mover::tests::TestEntry;
    use crate::mover::{RunEntry, RunProgress};

    fn secs(n: i64) -> SignedDuration {
        SignedDuration::from_secs(n)
    }

    fn now() -> Time {
        Time::parse("2026-10-10T12:00:00Z").unwrap()
    }

    fn entry(
        size: i64,
        volume: &str,
        phase: usize,
        status: MoveStatus,
        elapsed_seconds: i64,
    ) -> RunEntry<TestEntry> {
        let started = status != MoveStatus::Pending;
        let finished = matches!(status, MoveStatus::Done | MoveStatus::Failed);
        RunEntry {
            entry: TestEntry {
                size,
                phase,
                ..TestEntry::default()
            },
            status,
            error: String::new(),
            started: if started {
                now().minus(secs(elapsed_seconds))
            } else {
                Time::ZERO
            },
            finished: if finished { now() } else { Time::ZERO },
            volume: volume.into(),
            landed_path: None,
            reported: false,
        }
    }

    #[test]
    fn estimates_from_observed_moves() {
        use MoveStatus::{Done, Failed, Moving, Pending};
        // Arbitrary byte units, so the critical path is easy to check by hand:
        // volume A moves 10 units/s, B moves 5 units/s.
        let a = || entry(100, "a", 0, Done, 10);
        let b = || entry(100, "b", 0, Done, 20);
        let known = |percent, seconds| (percent, secs(seconds), true, false);
        let unknown = |percent| (percent, secs(0), false, false);
        let overdue = |percent| (percent, secs(0), false, true);
        let cases = [
            ("empty snapshot", vec![], unknown(0)),
            (
                "a first large transfer has no sample",
                vec![entry(1000, "a", 0, Moving, 60)],
                unknown(0),
            ),
            (
                "sizes outweigh item counts",
                vec![a(), entry(900, "a", 0, Pending, 0)],
                known(10, 90),
            ),
            (
                "active elapsed deducted",
                vec![a(), entry(100, "a", 0, Moving, 4)],
                known(50, 6),
            ),
            (
                "same volume queue is serial",
                vec![
                    a(),
                    entry(100, "a", 0, Moving, 4),
                    entry(200, "a", 0, Pending, 0),
                ],
                known(25, 26),
            ),
            (
                "parallel queues use the slowest drive",
                vec![
                    a(),
                    b(),
                    entry(200, "a", 0, Pending, 0),
                    entry(200, "b", 0, Pending, 0),
                ],
                known(33, 40),
            ),
            (
                "dependent phases add",
                vec![
                    a(),
                    b(),
                    entry(200, "a", 0, Pending, 0),
                    entry(200, "b", 1, Pending, 0),
                ],
                known(33, 60),
            ),
            (
                "a new drive borrows the pooled pace",
                vec![a(), b(), entry(200, "c", 0, Pending, 0)],
                known(50, 30),
            ),
            (
                "failures resolve work without training the pace",
                vec![
                    a(),
                    entry(800, "a", 0, Failed, 1),
                    entry(100, "a", 0, Pending, 0),
                ],
                known(90, 10),
            ),
            (
                "only failed samples cannot predict",
                vec![
                    entry(100, "a", 0, Failed, 1),
                    entry(100, "a", 0, Pending, 0),
                ],
                unknown(50),
            ),
            (
                "missing sizes use the observed item duration",
                vec![entry(0, "a", 0, Done, 10), entry(0, "a", 0, Pending, 0)],
                known(50, 10),
            ),
            (
                "mixed sizes keep unknown work visible",
                vec![a(), entry(0, "a", 0, Pending, 0)],
                known(50, 10),
            ),
            (
                "invalid sizes are treated as unknown",
                vec![a(), entry(-100, "a", 0, Pending, 0)],
                known(50, 10),
            ),
            (
                "an overdue transfer cannot promise zero",
                vec![a(), entry(100, "a", 0, Moving, 60)],
                overdue(50),
            ),
            (
                "an overdue parallel drive invalidates the entire ETA",
                vec![
                    a(),
                    b(),
                    entry(100, "a", 0, Moving, 60),
                    entry(1000, "b", 0, Pending, 0),
                ],
                overdue(15),
            ),
            (
                "pending completion never rounds to 100",
                vec![a(), entry(0, "a", 0, Failed, 0)],
                known(99, 0),
            ),
            (
                "zero duration is not a sample",
                vec![entry(100, "a", 0, Done, 0), entry(100, "a", 0, Pending, 0)],
                unknown(50),
            ),
            (
                "an implausible size is still a duration",
                vec![
                    entry(1, "a", 0, Done, 86400),
                    entry(i64::MAX, "a", 0, Pending, 0),
                ],
                known(0, 3_155_760_000),
            ),
        ];
        for (name, entries, (percent, remaining, known, overdue)) in cases {
            let snapshot = RunSnapshot {
                started: now().minus(secs(3600)),
                entries,
                ..RunSnapshot::default()
            };
            let expected = Estimate {
                percent,
                elapsed: secs(3600),
                remaining,
                known,
                overdue,
            };
            assert_eq!(snapshot.estimate(now()), expected, "{name}");
        }
    }

    #[test]
    fn a_finished_run_freezes_and_the_clock_never_runs_backwards() {
        let done = RunSnapshot::<TestEntry> {
            started: now().minus(secs(3600)),
            finished: now().minus(secs(60)),
            done: true,
            ..RunSnapshot::default()
        };
        let estimate = done.estimate(now());
        assert_eq!((estimate.percent, estimate.known), (100, true));
        assert_eq!(
            (estimate.elapsed, estimate.remaining),
            (secs(3540), secs(0))
        );

        let future = RunSnapshot::<TestEntry> {
            started: now().plus(secs(60)),
            ..RunSnapshot::default()
        };
        assert_eq!(future.estimate(now()).elapsed, secs(0));
        assert_eq!(
            RunSnapshot::<TestEntry>::default().estimate(now()).elapsed,
            secs(0)
        );
    }

    /// Different roots on the same physical device are estimated as a single
    /// serial queue; paths with unknown devices stay independent, just as they
    /// run.
    #[test]
    fn a_shared_volume_is_one_queue() {
        let entries = ["/cold/a", "/cold/b", "/cold/a"].map(|dest| TestEntry {
            size: 100,
            dest: dest.into(),
            ..TestEntry::default()
        });
        let shared = BTreeMap::from([("/cold/a".into(), 42), ("/cold/b".into(), 42)]);
        for (volume_of, remaining) in [(shared, 20), (BTreeMap::new(), 10)] {
            let progress = RunProgress::new(&entries, &volume_of, false);
            progress.start(0);
            let moving = progress.snapshot();
            assert!(moving.entries[0].started >= moving.started);
            assert!(moving.entries[0].finished.is_zero());
            progress.finish(0);
            let mut done = progress.snapshot();
            assert!(done.entries[0].finished >= done.entries[0].started);
            assert!(
                moving.entries[0].finished.is_zero(),
                "an earlier snapshot changed"
            );

            done.entries[0].started = now().minus(secs(10));
            done.entries[0].finished = now();
            assert_eq!(done.estimate(now()).remaining, secs(remaining));
        }
    }

    #[test]
    fn a_skipped_move_has_no_start() {
        let progress = RunProgress::new(&[TestEntry::default()], &BTreeMap::new(), false);
        progress.fail(0, &anyhow::anyhow!("not attempted"));
        let skipped = &progress.snapshot().entries[0];
        assert!(skipped.started.is_zero() && !skipped.finished.is_zero());
    }
}
