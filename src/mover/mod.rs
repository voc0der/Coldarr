//! Executes a move plan by asking the app that owns each item to relocate it -
//! Radarr/Sonarr for library items, the download client for downloads - so the owning
//! app's database stays the source of truth. Coldarr never moves media files
//! itself.
//!
//! Moves are serialized per destination physical volume: never more than one
//! move in flight against the same disk at a time, though different volumes
//! proceed concurrently. Firing every move in a plan at once, all at the same
//! instant, is what caused a real deployment's storage subsystem to hang badly
//! enough to take the whole host down - a burst of simultaneous large writes
//! across several files/drives is a very different load profile than steady,
//! one-at-a-time movement. Hot storage (a read source, not a write target) isn't
//! throttled at all.
//!
//! A plan can also contain moves that free capacity (e.g. reclaiming a grow-risk
//! item back to hot) that other moves in the same plan depend on - a fill might
//! only be possible because an earlier reclaim freed cold room, and a reclaim
//! might only be possible because an earlier fill freed hot room. The planner
//! resolves this by stamping each entry with a phase number reflecting real
//! dependency order (see [`crate::planner::MoveEntry::phase`]), and a run
//! executes phases strictly in that order, waiting for one to fully land -
//! including settling - before the next begins. See [`run`].
//!
//! That machinery - phases, per-volume queues, the room re-check before each
//! move, and waiting for a move to land - is the same whichever app does the
//! moving, and exists once, in [`run`]. What differs is behind an [`Executor`]:
//! how a move is requested, how the app confirms it landed, and what happens
//! once it has. [`ArrMover`] is the Radarr/Sonarr one.

mod arr;
mod estimate;
mod lock;
mod progress;
mod settle;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Error, anyhow, bail};

use crate::diskusage::{self, Usage, percent_used};
pub use arr::{ArrMover, MoveReporter, size_landed};
pub use estimate::Estimate;
pub use lock::Lock;
pub use progress::{MoveStatus, RunEntry, RunProgress, RunSnapshot};

/// One planned move, as the shared engine sees it - whichever app carries it
/// out.
pub trait Entry: Clone + Send + Sync + 'static {
    /// Names the move in errors and progress.
    fn title(&self) -> &str;
    /// How many bytes the move adds at its destination; zero or less when
    /// unknown.
    fn size_bytes(&self) -> i64;
    /// The tier path the move writes to - what's checked for room beforehand,
    /// and watched while it lands.
    fn destination(&self) -> &str;
    /// Orders dependent moves (see [`crate::planner::MoveEntry::phase`]).
    fn phase(&self) -> usize;
    /// The destination's hard usage ceiling, in percent; zero for none.
    fn max_used_percent(&self) -> f64;
}

/// Why a move request didn't go through.
#[derive(Debug)]
pub enum RequestError {
    /// The app provably turned the request down, so nothing from it can still be
    /// writing.
    Rejected(Error),
    /// Anything else - a request whose answer was lost, say - may have been
    /// accepted, so the destination is treated as busy.
    Unknown(Error),
}

/// What the app says about a move it was asked for.
#[derive(Debug)]
pub enum Landing {
    /// Fully landed, at this path.
    Landed(String),
    /// Still under way, or it couldn't be told; worth asking again.
    Unconfirmed(Error),
    /// The app reports the move itself went wrong, so there's nothing left to
    /// wait for.
    Failed(Error),
}

/// Carries out one app's moves for the shared engine.
pub trait Executor<E>: Send + Sync + 'static {
    /// Asks the app to start moving `entry`. It returns once the app has
    /// accepted the request - the move itself runs inside the app.
    fn request(&self, entry: &E) -> Result<(), RequestError>;
    /// Asks the app whether `entry` has fully landed, and where.
    fn confirm_landed(&self, entry: &E) -> Landing;
    /// Finishes a confirmed move - recording it, telling anything downstream -
    /// and returns whether a downstream report succeeded (see
    /// [`RunEntry::reported`]). An error is shown on the entry, but the move
    /// still counts as landed: its capacity change has happened.
    fn landed(&self, entry: &E, landed_path: &str) -> (bool, anyhow::Result<()>);
}

type StorageCheck = dyn Fn() -> anyhow::Result<()> + Send + Sync;
type StatFn = dyn Fn(&str) -> anyhow::Result<Usage> + Send + Sync;

/// The shared engine's settings.
#[derive(Clone)]
pub struct Options {
    /// When set, runs immediately before each move and fails that move without
    /// contacting the app if it returns an error - a drive can drop out partway
    /// through a run that takes hours.
    pub check_storage: Option<Arc<StorageCheck>>,

    /// How long a run waits, after asking the app to move an item, for it to
    /// actually land on disk before starting the next item queued for the same
    /// volume: usage is read every `settle_check_interval`, and worth confirming
    /// with the app once `settle_stable_checks` readings agree, until
    /// `settle_max_wait` runs out.
    pub settle_check_interval: Duration,
    pub settle_stable_checks: usize,
    pub settle_max_wait: Duration,

    /// Runs every entry of a phase in one queue, one at a time, whatever volume
    /// it's bound for.
    pub serial: bool,

    /// Where disk usage is read from; tests replace it to observe and control
    /// settling without touching a real filesystem.
    pub stat: Arc<StatFn>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            check_storage: None,
            settle_check_interval: Duration::from_secs(5),
            settle_stable_checks: 3,
            settle_max_wait: Duration::from_hours(6),
            serial: false,
            stat: Arc::new(diskusage::stat),
        }
    }
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("settle_check_interval", &self.settle_check_interval)
            .field("settle_stable_checks", &self.settle_stable_checks)
            .field("settle_max_wait", &self.settle_max_wait)
            .field("serial", &self.serial)
            .finish_non_exhaustive()
    }
}

/// Starts carrying out `entries` through `executor` and returns immediately with
/// a [`RunProgress`] the caller can poll or wait on; the moves themselves
/// continue in the background. `volume_of` groups destination paths that are
/// really the same physical volume (see [`diskusage::device_id`]) - a path
/// missing from it is treated as its own single-path volume, never merged with
/// another path unless they're known for certain to share a device.
///
/// Execution runs in as many sequential phases as the plan actually needs, in
/// ascending order - a later phase never starts until every earlier phase has
/// fully landed on disk (including settling), since the planner may only have
/// found some later-phase entries a valid move because an earlier phase's
/// entries free the space they need. Within a phase, moves are serialized per
/// destination volume and concurrent across different volumes. If any entry in a
/// phase fails to land, later phases are not attempted: their capacity
/// assumptions depend on every physical move in that phase. A failure after a
/// confirmed landing (persisting its history, say) remains visible in the
/// progress but does not invalidate that capacity change. Entries blocked by an
/// unmet prerequisite are marked failed explicitly so a completed run never
/// leaves work silently pending.
pub fn run<E: Entry>(
    executor: impl Executor<E>,
    entries: &[E],
    volume_of: &BTreeMap<String, u64>,
    options: Options,
) -> Arc<RunProgress<E>> {
    let progress = Arc::new(RunProgress::new(entries, volume_of, options.serial));
    let mut phases: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, e) in entries.iter().enumerate() {
        phases.entry(e.phase()).or_default().push(i);
    }
    let runner = Runner {
        executor,
        options,
        progress: Arc::clone(&progress),
        entries: entries.to_vec(),
    };
    thread::spawn(move || {
        let _done = MarkDone(Arc::clone(&runner.progress));
        let mut failed_phase = None;
        for (phase, indices) in phases {
            match failed_phase {
                None if runner.run_phase(&indices) => {}
                None => failed_phase = Some(phase),
                Some(failed) => {
                    for i in indices {
                        let err = anyhow!("not attempted: prerequisite phase {failed} failed");
                        runner.progress.fail(i, &err);
                    }
                }
            }
        }
    });
    progress
}

/// Marks the run finished however its thread ends, so nobody waits forever on
/// one that broke.
struct MarkDone<E: Entry>(Arc<RunProgress<E>>);

impl<E: Entry> Drop for MarkDone<E> {
    fn drop(&mut self) {
        self.0.mark_done();
    }
}

struct Runner<E: Entry, X> {
    executor: X,
    options: Options,
    progress: Arc<RunProgress<E>>,
    entries: Vec<E>,
}

/// How one move ended, as far as the rest of its run is concerned.
#[derive(Clone, Copy)]
struct Outcome {
    /// The physical move landed. True even for a move whose visible status is
    /// failed because its bookkeeping did (recording history, say): the
    /// disk-space change later phases depend on has happened.
    landed: bool,
    /// It is safe to start another move to the same destination volume.
    volume_free: bool,
}

impl<E: Entry, X: Executor<E>> Runner<E, X> {
    /// Groups the given entries by destination volume and runs each group's
    /// moves serially, with different volumes proceeding concurrently; it blocks
    /// until every move in this phase has finished (including settling), and
    /// returns whether all physical moves landed.
    ///
    /// An accepted move whose landing cannot be confirmed, or a command whose
    /// response was lost after it may have been accepted, also stops the rest of
    /// that destination volume's queue. The transfer may still be running, so
    /// starting another write to the same volume would defeat the very
    /// serialization this module provides. Other volume groups in the same phase
    /// are independent and are allowed to finish.
    fn run_phase(&self, indices: &[usize]) -> bool {
        let queues = self.progress.queues(indices);
        let all_landed = AtomicBool::new(true);
        thread::scope(|scope| {
            for queue in &queues {
                scope.spawn(|| {
                    if !self.run_queue(queue) {
                        all_landed.store(false, Ordering::Relaxed);
                    }
                });
            }
        });
        all_landed.into_inner()
    }

    fn run_queue(&self, queue: &[usize]) -> bool {
        let mut all_landed = true;
        for (position, &i) in queue.iter().enumerate() {
            let outcome = self.run_one(i);
            all_landed &= outcome.landed;
            if outcome.volume_free {
                continue;
            }
            for &blocked in &queue[position + 1..] {
                let err = anyhow!(
                    "not attempted: a previous move command to this destination volume may still be running"
                );
                self.progress.fail(blocked, &err);
            }
            return false;
        }
        all_landed
    }

    fn run_one(&self, i: usize) -> Outcome {
        const NOT_STARTED: Outcome = Outcome {
            landed: false,
            volume_free: true,
        };
        const MAY_BE_RUNNING: Outcome = Outcome {
            landed: false,
            volume_free: false,
        };
        const LANDED: Outcome = Outcome {
            landed: true,
            volume_free: true,
        };

        let entry = &self.entries[i];
        self.progress.start(i);

        let checked = self
            .options
            .check_storage
            .as_ref()
            .map_or(Ok(()), |check| check());
        if let Err(err) = checked.and_then(|()| self.verify_room(entry)) {
            self.progress.fail(i, &err);
            return NOT_STARTED;
        }

        match self.executor.request(entry) {
            Ok(()) => {}
            Err(RequestError::Rejected(err)) => {
                self.progress.fail(i, &err);
                return NOT_STARTED;
            }
            // The app may have accepted the move before the answer was lost, so
            // this conservatively stops the destination queue until a later apply
            // can establish fresh state.
            Err(RequestError::Unknown(err)) => {
                self.progress.fail(i, &err);
                return MAY_BE_RUNNING;
            }
        }

        let landed_path = match self.settle(entry) {
            Ok(path) => path,
            Err(err) => {
                self.progress.fail(i, &err);
                return MAY_BE_RUNNING;
            }
        };
        self.progress.set_landed_path(i, &landed_path);

        let (reported, recorded) = self.executor.landed(entry, &landed_path);
        self.progress.set_reported(i, reported);
        match recorded {
            Ok(()) => self.progress.finish(i),
            Err(err) => self.progress.fail(i, &err),
        }
        LANDED
    }

    /// Reads the destination again immediately before firing the move and
    /// refuses to proceed if it doesn't actually have room for the item right
    /// now. The plan's own capacity math is computed once, from a snapshot taken
    /// before the run started - a long-running apply, or anything else writing to
    /// the same destination in the meantime (another download landing, a
    /// concurrent process, drift from an earlier bug), can leave real free space
    /// short of what the plan assumed by the time this specific entry's turn
    /// comes up. This is the last line of defense against ever handing an app a
    /// move with nowhere for it to actually land or beyond the destination tier's
    /// hard usage ceiling - independent of whether the plan (or anything upstream
    /// of it) got the arithmetic right.
    fn verify_room(&self, entry: &E) -> anyhow::Result<()> {
        let (title, destination) = (entry.title(), entry.destination());
        // With no usable size there's nothing meaningful to check against - don't
        // invent a failure for data Coldarr doesn't have.
        let Some(need) = u64::try_from(entry.size_bytes()).ok().filter(|n| *n > 0) else {
            return Ok(());
        };
        // Without real free space to go by, fail safe rather than writing blind
        // on the plan's stale assumption alone.
        let usage = (self.options.stat)(destination).map_err(|err| {
            err.context(format!(
                "checking free space at {destination} before moving {title:?}"
            ))
        })?;
        if need > usage.free_bytes {
            const GIB: f64 = (1_u64 << 30) as f64;
            bail!(
                "refusing to move {title:?} to {destination}: only {:.1} GB free right now, need {:.1} GB - plan may be stale, re-run Plan",
                usage.free_bytes as f64 / GIB,
                need as f64 / GIB
            );
        }
        let ceiling = entry.max_used_percent();
        let projected = percent_used(usage.used_bytes + need, usage.free_bytes - need);
        if ceiling > 0.0 && projected > ceiling {
            bail!(
                "refusing to move {title:?} to {destination}: it would leave the destination {projected:.1}% used, above its {ceiling:.1}% hard ceiling - plan may be stale, re-run Plan"
            );
        }
        Ok(())
    }
}
