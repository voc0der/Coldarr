//! Applies running in the background, and what their pages show of them.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use anyhow::bail;
use askama::Template;
use jiff::SignedDuration;

use super::removal::RemovalResult;
use super::web::Response;
use super::{Server, filters};
use crate::config::MediaServer;
use crate::diskusage::gb;
use crate::engine::Engine;
use crate::mover::{Entry, Lock, MoveStatus, RunProgress, RunSnapshot};
use crate::time::Time;
use crate::{paths, planner, torrents};

/// How long a finished apply's result stays pinned to the top of its page. Past that, it's
/// stale news rather than something worth pushing the fresh preview down for.
const RESULT_LIFE: SignedDuration = SignedDuration::from_hours(1);

/// The last apply of each kind. Both hold the mover lock, so only one of either is ever
/// running.
#[derive(Default)]
pub struct Runs {
    pub library: Option<Arc<ApplyRun<planner::MoveEntry>>>,
    pub downloads: Option<Arc<ApplyRun<torrents::MoveEntry>>>,
    /// What the last removal by hand did, until the Downloads page has shown it.
    pub removal: Option<RemovalResult>,
}

impl Runs {
    fn active(&self) -> bool {
        self.library.as_ref().is_some_and(|run| run.active())
            || self.downloads.as_ref().is_some_and(|run| run.active())
    }
}

/// One apply, from its first move to the end of whatever follows the last.
pub struct ApplyRun<E> {
    pub progress: Arc<RunProgress<E>>,
    state: Mutex<State>,
    ended: Condvar,
}

struct State {
    /// Set until the run is completely finished - past the moves, past what follows them
    /// (the media server's update, relabeling downloads), and past releasing the mover lock. The
    /// moves finishing is not the end of the run: the server can take minutes to notice them,
    /// and an apply let in meanwhile would only get as far as the lock and die there.
    active: bool,
    /// A line about the run beyond its moves.
    note: String,
}

impl<E: Entry> ApplyRun<E> {
    /// Follows moves that have started: `after` gets what became of them, and the lock is
    /// released once it returns.
    pub fn follow(
        progress: Arc<RunProgress<E>>,
        lock: Lock,
        note: String,
        after: impl FnOnce(&ApplyRun<E>, &RunSnapshot<E>) + Send + 'static,
    ) -> Arc<ApplyRun<E>> {
        let state = Mutex::new(State { active: true, note });
        let run = Arc::new(ApplyRun {
            progress,
            state,
            ended: Condvar::new(),
        });
        let end = End {
            run: run.clone(),
            lock: Some(lock),
        };
        thread::spawn(move || {
            let result = end.run.progress.wait();
            after(&end.run, &result);
        });
        run
    }
}

impl<E> ApplyRun<E> {
    pub fn active(&self) -> bool {
        self.state.lock().unwrap().active
    }

    pub fn note(&self) -> String {
        self.state.lock().unwrap().note.clone()
    }

    pub fn set_note(&self, note: String) {
        self.state.lock().unwrap().note = note;
    }

    /// Blocks until the run is completely finished.
    pub fn wait(&self) {
        let state = self.state.lock().unwrap();
        drop(self.ended.wait_while(state, |state| state.active).unwrap());
    }
}

/// Ends a run however its thread does. The lock is released before the run stops counting
/// as active - never the reverse, or an apply let in between would fail on the lock.
struct End<E> {
    run: Arc<ApplyRun<E>>,
    lock: Option<Lock>,
}

impl<E> Drop for End<E> {
    fn drop(&mut self) {
        self.lock = None;
        self.run.state.lock().unwrap().active = false;
        self.run.ended.notify_all();
    }
}

impl Server {
    /// Whether an apply, library or downloads, is under way - what every Apply button and
    /// scheduled task goes by.
    pub(super) fn applying(&self) -> bool {
        self.runs.lock().unwrap().active()
    }

    /// Takes the mover lock for an apply, if it's safe to start one. The lock only keeps out
    /// another Coldarr apply and goes away with Coldarr's process, while moves already handed
    /// to Radarr/Sonarr or the download client keep copying on their own; asking them is what keeps a
    /// new run from starting on top of an earlier one's after a crash or restart. A failed
    /// check refuses rather than assuming idle.
    pub(super) fn begin_apply(&self, engine: &Engine) -> anyhow::Result<Lock> {
        if let Some(busy) = engine.moves_in_flight()? {
            bail!("refusing to apply: {busy}");
        }
        engine.check_storage()?;
        self.lock_moves()
    }

    pub(super) fn lock_moves(&self) -> anyhow::Result<Lock> {
        Lock::acquire(&paths::dir(&self.config_path))
    }
}

/// An apply as its page shows it, polling for updates while it runs.
#[derive(Template)]
#[template(path = "partials/apply_status.html")]
pub struct ApplyStatus {
    poll: &'static str,
    /// Whether the run moves strictly one item at a time, rather than one per destination
    /// volume.
    one_at_a_time: bool,
    note: String,
    pub running: bool,
    /// The media server that's still being told, once every move has landed. The table is final by then,
    /// so without saying so the page would look idle for minutes while still refusing to
    /// start another apply.
    syncing: Option<&'static str>,
    finished: Option<Time>,
    moved: usize,
    failed: usize,
    moves: Vec<Move>,
    percent: u32,
    elapsed: String,
    remaining: String,
    hint: &'static str,
    total_size: Option<String>,
}

struct Move {
    title: String,
    to: String,
    status: MoveStatus,
    error: String,
}

impl ApplyStatus {
    pub fn library(
        run: &ApplyRun<planner::MoveEntry>,
        server: MediaServer,
        now: Time,
    ) -> Option<ApplyStatus> {
        let to = |e: &planner::MoveEntry| format!("{} ({})", e.to_tier, e.to_path);
        let mut status = ApplyStatus::follow(run, now, to)?;
        status.poll = "/plan/apply/status/partial";
        status.syncing = (status.running && status.finished.is_some()).then_some(server.title());
        Some(status)
    }

    pub fn downloads(run: &ApplyRun<torrents::MoveEntry>, now: Time) -> Option<ApplyStatus> {
        let to = |e: &torrents::MoveEntry| format!("{} ({})", e.to_tier, e.location);
        let mut status = ApplyStatus::follow(run, now, to)?;
        status.poll = "/downloads/apply/status/partial";
        status.one_at_a_time = true;
        Some(status)
    }

    /// `None` once a finished run is old news.
    fn follow<E: Entry>(
        run: &ApplyRun<E>,
        now: Time,
        to: impl Fn(&E) -> String,
    ) -> Option<ApplyStatus> {
        // Read before the moves, so a run that ends in between is never shown as over with
        // moves still under way.
        let running = run.active();
        let result = run.progress.snapshot();
        if !running && now.since(result.finished) > RESULT_LIFE {
            return None;
        }
        let status = ApplyStatus::of(&result, now, to);
        Some(ApplyStatus {
            running,
            note: run.note(),
            ..status
        })
    }

    fn of<E: Entry>(result: &RunSnapshot<E>, now: Time, to: impl Fn(&E) -> String) -> ApplyStatus {
        let estimate = result.estimate(now);
        let (remaining, hint) = if result.done {
            ("Moves finished".to_string(), "")
        } else if estimate.overdue {
            (
                "Re-estimating…".to_string(),
                "A current move is taking longer than the observed pace. The estimate will update when it finishes.",
            )
        } else if estimate.known {
            (
                format!("About {} left", rough_duration(estimate.remaining)),
                "Based on move sizes and observed pace per drive. Final library updates may take extra time.",
            )
        } else {
            (
                "Estimating…".to_string(),
                "Waiting for the first completed move to learn the transfer pace.",
            )
        };
        let bytes: i64 = result
            .entries
            .iter()
            .map(|e| e.entry.size_bytes().max(0))
            .sum();
        let moves = result.entries.iter().map(|e| Move {
            title: e.entry.title().to_string(),
            to: to(&e.entry),
            status: e.status,
            error: e.error.clone(),
        });
        ApplyStatus {
            poll: "",
            one_at_a_time: false,
            note: String::new(),
            running: !result.done,
            syncing: None,
            finished: result.done.then_some(result.finished),
            moved: result.moved().count(),
            failed: result.failed().count(),
            moves: moves.collect(),
            percent: estimate.percent,
            elapsed: rough_duration(estimate.elapsed),
            remaining,
            hint,
            total_size: (bytes > 0).then(|| gb(bytes)),
        }
    }

    /// The polled part of the page. Once the run is over, htmx is told to reload the page
    /// instead of swapping just this part, so what comes back with it - the fresh preview -
    /// shows without anyone reloading by hand.
    pub fn respond(status: Option<ApplyStatus>) -> Response {
        let running = status.as_ref().is_some_and(|status| status.running);
        let response = match status {
            Some(status) => Response::page(&status),
            None => Response::text(hyper::StatusCode::OK, ""),
        };
        if running { response } else { response.reload() }
    }
}

/// Rounded up to minutes: a countdown to the second implies more certainty than timing whole
/// moves can give, especially while a large one is running.
fn rough_duration(duration: SignedDuration) -> String {
    if duration < SignedDuration::from_mins(1) {
        return "< 1m".to_string();
    }
    let minutes = duration.unsigned_abs().as_nanos().div_ceil(60_000_000_000);
    let hours = minutes.div_ceil(60);
    match minutes {
        ..60 => format!("{minutes}m"),
        60..1440 => format!("{}h {}m", minutes / 60, minutes % 60),
        _ => format!("{}d {}h", hours / 24, hours % 24),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mover::RunEntry;

    #[test]
    fn a_run_says_how_far_along_it_is() {
        let now = Time::now();
        let ago = |minutes| now.minus(SignedDuration::from_mins(minutes));
        let item = |size_bytes| torrents::MoveEntry {
            size_bytes,
            ..torrents::MoveEntry::default()
        };
        let entry = |status, size, started, finished| {
            let mut entry = RunEntry::pending(item(size), "disk".into());
            (entry.status, entry.started, entry.finished) = (status, started, finished);
            entry
        };
        let mut state = RunSnapshot {
            started: ago(6),
            entries: vec![
                entry(MoveStatus::Done, 50 << 30, ago(6), ago(1)),
                entry(MoveStatus::Moving, 50 << 30, ago(1), Time::ZERO),
            ],
            ..RunSnapshot::default()
        };
        let check =
            |state: &RunSnapshot<torrents::MoveEntry>, now, wanted: &[&str], unwanted: &[&str]| {
                let page = ApplyStatus::of(state, now, |_| String::new())
                    .render()
                    .unwrap();
                for wanted in wanted {
                    assert!(page.contains(wanted), "no {wanted:?} in:\n{page}");
                }
                for unwanted in unwanted {
                    assert!(!page.contains(unwanted), "{unwanted:?} in:\n{page}");
                }
            };

        check(
            &state,
            now,
            &[
                "role=\"progressbar\"",
                "aria-valuenow=\"50\"",
                "width: 50%",
                "every 2s",
                "is-running",
                "About 4m left",
                "6m move time",
                "1 of 2 moves processed · 100.0 GB planned",
                "running - one move at a time per destination volume",
            ],
            &["apply-progress-complete"],
        );
        let later = now.plus(SignedDuration::from_mins(5));
        check(
            &state,
            later,
            &["Re-estimating…", "taking longer than the observed pace"],
            &[],
        );

        // A failure says nothing about how long moves take.
        state.entries[0].status = MoveStatus::Failed;
        let learning = [
            "Estimating…",
            "Waiting for the first completed move",
            "1 failed",
        ];
        check(&state, now, &learning, &["About "]);

        state.entries[1].status = MoveStatus::Done;
        (state.done, state.finished) = (true, now);
        let later = now.plus(SignedDuration::from_hours(1));
        let finished = [
            "aria-valuenow=\"100\"",
            "6m move time",
            "Finished with errors",
        ];
        check(
            &state,
            later,
            &finished,
            &["every 2s", "is-running", "apply-progress-complete"],
        );

        state.entries.remove(0);
        check(
            &state,
            now,
            &["Moves finished", "apply-progress-complete"],
            &["every 2s"],
        );

        let unknown = RunSnapshot {
            entries: vec![entry(MoveStatus::Pending, 0, now, now)],
            ..RunSnapshot::default()
        };
        check(
            &unknown,
            now,
            &["aria-valuenow=\"0\"", "pending"],
            &["GB planned"],
        );
    }

    #[test]
    fn durations_are_rounded_up_to_minutes() {
        for (seconds, want) in [
            (0, "< 1m"),
            (59, "< 1m"),
            (60, "1m"),
            (61, "2m"),
            (59 * 60, "59m"),
            (59 * 60 + 1, "1h 0m"),
            (90 * 60, "1h 30m"),
            (24 * 3600 - 1, "1d 0h"),
            (24 * 3600, "1d 0h"),
            (24 * 3600 + 1, "1d 1h"),
            (50 * 3600, "2d 2h"),
        ] {
            assert_eq!(
                rough_duration(SignedDuration::from_secs(seconds)),
                want,
                "{seconds}s"
            );
        }
    }
}
