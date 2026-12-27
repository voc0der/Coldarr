use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Condvar, Mutex};

use super::Entry;
use crate::time::Time;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveStatus {
    Pending,
    Moving,
    Done,
    Failed,
}

impl fmt::Display for MoveStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            MoveStatus::Pending => "pending",
            MoveStatus::Moving => "moving",
            MoveStatus::Done => "done",
            MoveStatus::Failed => "failed",
        })
    }
}

/// One entry of a run and how it's going.
#[derive(Clone, Debug, PartialEq)]
pub struct RunEntry<E> {
    pub entry: E,
    pub status: MoveStatus,
    /// Why it failed; empty if it hasn't.
    pub error: String,
    /// Timing includes the command, settling, and reporting, so estimates
    /// reflect how long each move actually occupies its destination queue. Zero
    /// until it happens.
    pub started: Time,
    pub finished: Time,
    /// The queue this entry waits in.
    pub(super) volume: String,
    /// The item's own folder after the move, as the app reports it once the
    /// transfer is confirmed landed - not the entry's destination, which is only
    /// the tier root every item in that tier shares. Consumers that need to point
    /// at the item itself (notifying Jellyfin, which keys items by their exact
    /// path) need this; guessing it by joining the destination with the old
    /// folder's name would be wrong for any item Radarr/Sonarr renamed as part of
    /// the move. `None` if the move never landed.
    pub landed_path: Option<String>,
    /// A downstream consumer (see [`super::MoveReporter`]) was successfully told
    /// about this move as it landed, rather than at the end of the run.
    ///
    /// Consumers need this to avoid reporting the same path twice: Jellyfin
    /// restarts its library-monitor debounce every time a path it already has
    /// pending is reported again, so a redundant second report delays the rescan
    /// the first one asked for. False also covers "the mid-run report failed",
    /// which is why it means "still needs reporting" rather than merely "no
    /// reporter was configured".
    pub reported: bool,
}

impl<E> RunEntry<E> {
    pub(crate) fn pending(entry: E, volume: String) -> RunEntry<E> {
        RunEntry {
            entry,
            status: MoveStatus::Pending,
            error: String::new(),
            started: Time::ZERO,
            finished: Time::ZERO,
            volume,
            landed_path: None,
            reported: false,
        }
    }
}

/// A point-in-time copy of a run's state.
#[derive(Clone, Debug, PartialEq)]
pub struct RunSnapshot<E> {
    pub started: Time,
    pub finished: Time,
    pub done: bool,
    pub entries: Vec<RunEntry<E>>,
}

impl<E> Default for RunSnapshot<E> {
    fn default() -> Self {
        RunSnapshot {
            started: Time::ZERO,
            finished: Time::ZERO,
            done: false,
            entries: Vec::new(),
        }
    }
}

impl<E> RunSnapshot<E> {
    pub fn moved(&self) -> impl Iterator<Item = &RunEntry<E>> {
        self.with_status(MoveStatus::Done)
    }

    pub fn failed(&self) -> impl Iterator<Item = &RunEntry<E>> {
        self.with_status(MoveStatus::Failed)
    }

    fn with_status(&self, status: MoveStatus) -> impl Iterator<Item = &RunEntry<E>> {
        self.entries.iter().filter(move |e| e.status == status)
    }
}

/// A live view of an in-progress (or completed) run.
#[derive(Debug)]
pub struct RunProgress<E> {
    state: Mutex<RunSnapshot<E>>,
    changed: Condvar,
}

impl<E: Entry> RunProgress<E> {
    pub(super) fn new(
        entries: &[E],
        volume_of: &BTreeMap<String, u64>,
        serial: bool,
    ) -> RunProgress<E> {
        let entries = entries
            .iter()
            .map(|e| {
                let volume = if serial {
                    "serial".to_string()
                } else {
                    volume_key(e.destination(), volume_of)
                };
                RunEntry::pending(e.clone(), volume)
            })
            .collect();
        RunProgress {
            state: Mutex::new(RunSnapshot {
                started: Time::now(),
                entries,
                ..RunSnapshot::default()
            }),
            changed: Condvar::new(),
        }
    }

    /// A run that's just so, for tests.
    #[cfg(test)]
    pub fn at(state: RunSnapshot<E>) -> std::sync::Arc<RunProgress<E>> {
        std::sync::Arc::new(RunProgress {
            state: Mutex::new(state),
            changed: Condvar::new(),
        })
    }

    /// A copy of the current state.
    pub fn snapshot(&self) -> RunSnapshot<E> {
        self.state.lock().unwrap().clone()
    }

    /// Blocks until the run has finished - every volume's queue drained - and
    /// returns how it ended.
    pub fn wait(&self) -> RunSnapshot<E> {
        let state = self.state.lock().unwrap();
        self.changed.wait_while(state, |s| !s.done).unwrap().clone()
    }

    /// Blocks until some entry's status is no longer what it was in `seen`, or the run
    /// has finished, and returns the state then. An empty `seen` returns right away.
    pub fn wait_for_change(&self, seen: &RunSnapshot<E>) -> RunSnapshot<E> {
        let statuses = |s: &RunSnapshot<E>| -> Vec<MoveStatus> {
            s.entries.iter().map(|e| e.status).collect()
        };
        let seen = statuses(seen);
        let state = self.state.lock().unwrap();
        let waiting = |s: &mut RunSnapshot<E>| !s.done && statuses(s) == seen;
        self.changed.wait_while(state, waiting).unwrap().clone()
    }

    /// The given entries, split into the queues they wait in.
    pub(super) fn queues(&self, indices: &[usize]) -> Vec<Vec<usize>> {
        let state = self.state.lock().unwrap();
        let mut queues: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for &i in indices {
            queues.entry(&state.entries[i].volume).or_default().push(i);
        }
        queues.into_values().collect()
    }

    fn update(&self, i: usize, change: impl FnOnce(&mut RunEntry<E>)) {
        change(&mut self.state.lock().unwrap().entries[i]);
        self.changed.notify_all();
    }

    pub(super) fn start(&self, i: usize) {
        self.update(i, |e| {
            e.status = MoveStatus::Moving;
            e.started = Time::now();
        });
    }

    pub(super) fn finish(&self, i: usize) {
        self.update(i, |e| {
            e.status = MoveStatus::Done;
            e.finished = Time::now();
        });
    }

    pub(super) fn fail(&self, i: usize, err: &anyhow::Error) {
        self.update(i, |e| {
            e.status = MoveStatus::Failed;
            e.finished = Time::now();
            e.error = format!("{err:#}");
        });
    }

    pub(super) fn set_landed_path(&self, i: usize, path: &str) {
        self.update(i, |e| e.landed_path = Some(path.to_string()));
    }

    pub(super) fn set_reported(&self, i: usize, reported: bool) {
        self.update(i, |e| e.reported = reported);
    }

    pub(super) fn mark_done(&self) {
        let mut state = self.state.lock().unwrap();
        let unfinished =
            |e: &&mut RunEntry<E>| matches!(e.status, MoveStatus::Pending | MoveStatus::Moving);
        // Only a run that broke leaves any.
        for e in state.entries.iter_mut().filter(unfinished) {
            e.status = MoveStatus::Failed;
            e.finished = Time::now();
            e.error = "the run stopped unexpectedly".to_string();
        }
        state.done = true;
        state.finished = Time::now();
        self.changed.notify_all();
    }
}

fn volume_key(path: &str, volume_of: &BTreeMap<String, u64>) -> String {
    match volume_of.get(path) {
        Some(device) => format!("dev:{device}"),
        None => format!("path:{path}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes_are_only_shared_when_known_to_be() {
        let volume_of = [("/a", 1), ("/b", 1), ("/c", 2)];
        let volume_of = volume_of.map(|(path, dev)| (path.to_string(), dev)).into();
        let key = |path| volume_key(path, &volume_of);
        assert_eq!(key("/a"), key("/b"));
        assert_ne!(key("/a"), key("/c"));
        assert_ne!(key("/unknown1"), key("/unknown2"));
    }
}
