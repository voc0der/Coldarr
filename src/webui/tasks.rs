//! What the scheduled tasks do, and the "now" buttons of those that have one.

use std::sync::{Mutex, MutexGuard, TryLockError};

use anyhow::anyhow;

use super::Server;
use super::scheduler::Task;
use crate::diskusage::gb;
use crate::engine::Engine;
use crate::notify::{Level, Notifier};
use crate::time::Time;
use crate::{logf, orphans, paths};

/// Held by each of these while it runs, so that it never runs twice at once - not even when
/// someone clicks "now" as its schedule comes due.
#[derive(Default)]
pub(super) struct TaskLocks {
    pub rescan: Mutex<()>,
    pub links: Mutex<()>,
    pub cutoffs: Mutex<()>,
    pub orphans: Mutex<()>,
    pub trackers: Mutex<()>,
}

/// Takes a lock if it's free. One left behind by a panic is: it guards no data that could
/// have been left half-changed.
pub(super) fn take(lock: &Mutex<()>) -> Option<MutexGuard<'_, ()>> {
    match lock.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Why a scheduled task didn't do what it was meant to.
pub(super) enum Halt {
    /// Something that clears up by itself is in the way, so it doesn't count as a run: the
    /// next tick tries again.
    Retry(String),
    /// It won't clear up by itself within a minute, so this was the run. It's notified,
    /// under this title, and tried again when the schedule next says so, not every tick.
    Failed(&'static str, anyhow::Error),
}

impl Server {
    pub(super) fn run_scheduled(&self, task: Task, now: Time) {
        match task {
            Task::RunPlan => self.attempt(task, now, |n| self.scheduled_plan(n, now)),
            Task::RunTorrentPlan => {
                self.attempt(task, now, |n| self.scheduled_downloads_plan(n, now));
            }
            Task::ExpireSeeds => self.attempt(task, now, |n| self.expire_seeds(n, now)),
            Task::RescanCold => self.scheduled_check(task, &self.busy.rescan, now),
            Task::RefreshLinks => self.scheduled_check(task, &self.busy.links, now),
            Task::ScanCutoffs => self.scheduled_check(task, &self.busy.cutoffs, now),
            Task::ScanOrphans => self.scheduled_check(task, &self.busy.orphans, now),
            Task::ScanTrackers => self.scheduled_check(task, &self.busy.trackers, now),
        }
    }

    /// Runs a task that moves or removes things.
    fn attempt(&self, task: Task, now: Time, run: impl FnOnce(&Notifier) -> Result<(), Halt>) {
        let notifier = self.notifier();
        match run(&notifier) {
            Ok(()) => {}
            Err(Halt::Retry(why)) => {
                let name = task.log_name();
                logf!(
                    "scheduler: {name} is due, but {why} - skipping this tick, will retry next tick"
                );
                return;
            }
            Err(Halt::Failed(title, err)) => {
                logf!("scheduler: {}: {err:#}", task.log_name());
                notifier.summary(title, &format!("{err:#}"), Level::Failure);
            }
        }
        self.record_ran(task, now);
    }

    /// An engine to move or remove things with, unless an apply is already under way.
    pub(super) fn idle_engine(&self, failed: &'static str) -> Result<Engine, Halt> {
        if self.applying() {
            return Err(Halt::Retry("an apply is already in flight".into()));
        }
        self.engine().map_err(|err| Halt::Failed(failed, err))
    }

    /// Checks what a run waits for: moves running inside Radarr/Sonarr or the
    /// download client themselves, which survive Coldarr restarts and drain on their own. The run itself
    /// would refuse to start too, but building a plan from mid-move disk numbers is best not
    /// even begun.
    pub(super) fn wait_for_moves(&self, engine: &Engine) -> Result<(), Halt> {
        match engine.moves_in_flight() {
            Ok(None) => Ok(()),
            Ok(Some(busy)) => Err(Halt::Retry(busy)),
            Err(err) => Err(Halt::Retry(format!("{err:#}"))),
        }
    }

    /// The scheduled counterpart of the Apply button: plans afresh with whatever the policy
    /// is now, and carries it out.
    fn scheduled_plan(&self, n: &Notifier, now: Time) -> Result<(), Halt> {
        const FAILED: &str = "Scheduled apply failed";
        let engine = self.idle_engine(FAILED)?;
        self.wait_for_moves(&engine)?;
        engine
            .check_storage()
            .map_err(|err| Halt::Failed("Scheduled apply refused", err))?;

        // Cutoffs are scanned first, so that an unattended apply acts on current data even
        // if their own schedule is off. If that doesn't work out - say Radarr hiccups on
        // just this lookup - what's already known will do, rather than failing the apply.
        if let Some(_scanning) = take(&self.busy.cutoffs) {
            match self.refresh(Task::ScanCutoffs, &engine, now) {
                Ok(_) => self.record_ran(Task::ScanCutoffs, now),
                Err(err) => logf!(
                    "scheduler: run-plan: pre-plan quality-cutoff scan failed, proceeding with cached data: {err:#}"
                ),
            }
        } else {
            logf!(
                "scheduler: run-plan: a quality-cutoff scan is already in progress, proceeding with cached data"
            );
        }

        let inventory = engine
            .build_inventory(now)
            .map_err(|err| Halt::Failed(FAILED, err))?;
        let plan = engine.build_plan(&inventory, now);
        if plan.entries.is_empty() {
            n.summary(
                "Scheduled apply: nothing to move",
                "No cold-eligible items found on hot storage with room to accept them.",
                Level::Info,
            );
            return Ok(());
        }
        let restore = self.config().scheduler.start_userdata_restore_after_move;
        // Most likely something else holds the mover lock: an apply by hand that started
        // just now, or the CLI's.
        let run = self
            .start_library_run(engine, &inventory, &plan, restore)
            .map_err(|err| Halt::Retry(format!("{err:#}")))?;

        let n = n.clone();
        std::thread::spawn(move || {
            let result = run.progress.wait();
            let (moved, failed) = (result.moved().count(), result.failed().count());
            let level = if failed > 0 {
                Level::Warning
            } else {
                Level::Success
            };
            let body = format!("moved {}, failed {}", bold(&n, moved), bold(&n, failed));
            n.summary("Scheduled apply finished", &body, level);
            for entry in result.moved() {
                let (title, to) = (&entry.entry.item.title, &entry.entry);
                let body = format!("to {} ({})", n.bold(&to.to_tier), n.code(&to.to_path));
                n.item(&format!("Moved {title}"), &body, Level::Success);
            }
            for entry in result.failed() {
                let title = format!("Failed to move {}", entry.entry.item.title);
                n.item(&title, &n.code(&entry.error), Level::Failure);
            }
        });
        Ok(())
    }

    /// Runs a task that only looks at things. It counts as run whatever comes of it.
    fn scheduled_check(&self, task: Task, lock: &Mutex<()>, now: Time) {
        let name = task.log_name();
        let Some(_running) = take(lock) else {
            logf!(
                "scheduler: {name} is due, but a previous run is still going - skipping this tick"
            );
            return;
        };
        self.record_ran(task, now);
        let n = self.notifier();
        let checked = self.engine().and_then(|engine| {
            if task == Task::RescanCold {
                return rescan(&engine, &n, now);
            }
            let count = self.refresh(task, &engine, now)?;
            self.announce(task, &engine, &n, count);
            Ok(())
        });
        if let Err(err) = checked {
            logf!("scheduler: {name}: {err:#}");
            let title = match task {
                Task::RescanCold => "Cold storage check failed",
                Task::RefreshLinks => "Links cache refresh failed",
                Task::ScanCutoffs => "Quality-cutoff scan failed",
                Task::ScanOrphans => "Orphaned storage scan failed",
                _ => "Tracker scan failed",
            };
            n.summary(title, &format!("{err:#}"), Level::Failure);
        }
    }

    /// Runs one of the refreshing tasks while its button waits, and says what it did. It
    /// counts as a run, so that a schedule about to fire doesn't do it all again.
    pub(super) fn refresh_now(&self, task: Task) -> anyhow::Result<String> {
        let (lock, what) = match task {
            Task::RefreshLinks => (&self.busy.links, "refresh"),
            Task::ScanCutoffs => (&self.busy.cutoffs, "scan"),
            Task::ScanOrphans => (&self.busy.orphans, "scan"),
            _ => (&self.busy.trackers, "tracker scan"),
        };
        let _running = take(lock)
            .ok_or_else(|| anyhow!("a {what} is already in progress - try again shortly"))?;
        let now = Time::now();
        let count = self.refresh(task, &self.engine()?, now)?;
        self.record_ran(task, now);
        Ok(match task {
            Task::RefreshLinks => "Links cache refreshed.".into(),
            Task::ScanCutoffs => "Quality-cutoff scan finished.".into(),
            Task::ScanOrphans => "Orphaned storage scan finished.".into(),
            _ => format!("Tracker scan finished - {count} download(s) looked up."),
        })
    }

    /// Refreshes what a task is there to refresh. This is the only thing that does: each is
    /// too slow on a real library to happen as a page is opened. Returns how many downloads
    /// were looked up, for trackers.
    pub(super) fn refresh(&self, task: Task, engine: &Engine, now: Time) -> anyhow::Result<usize> {
        let (radarr, sonarr) = (engine.radarr.as_deref(), engine.sonarr.as_deref());
        match task {
            Task::RefreshLinks => {
                self.link_cache.refresh(
                    radarr,
                    sonarr,
                    engine.media_library().map(|library| &**library),
                )?;
            }
            Task::ScanCutoffs => engine.cutoffs.refresh(radarr, sonarr)?,
            Task::ScanOrphans => {
                self.orphans
                    .refresh(&orphan_sources(engine), &engine.config.tiers)?;
            }
            _ => {
                let (count, scanned) = engine.scan_trackers(now);
                return scanned.map(|()| count);
            }
        }
        Ok(0)
    }

    /// Sends what a scheduled refresh found.
    fn announce(&self, task: Task, engine: &Engine, n: &Notifier, count: usize) {
        match task {
            Task::RefreshLinks => n.summary(
                "Links cache refreshed",
                "Plan/History Links column lookups are up to date.",
                Level::Success,
            ),
            Task::ScanCutoffs => {
                let found = engine.cutoffs.get();
                let body = format!(
                    "{} movie(s), {} series with an unmet cutoff",
                    bold(n, found.radarr_unmet_ids.len()),
                    bold(n, found.sonarr_unmet_ids.len())
                );
                n.summary("Quality-cutoff scan finished", &body, Level::Success);
            }
            Task::ScanOrphans => self.announce_orphans(engine, n),
            _ => {
                let known = engine.trackers.get().seen.len();
                let body = format!(
                    "{} download(s) looked up, {} tracker(s) known",
                    bold(n, count),
                    bold(n, known)
                );
                n.summary("Tracker scan finished", &body, Level::Success);
            }
        }
    }

    fn announce_orphans(&self, engine: &Engine, n: &Notifier) {
        const TITLE: &str = "Orphaned storage scan finished";
        let found = self.orphans.get();
        let (downloads, library): (Vec<_>, Vec<_>) = found
            .candidates
            .iter()
            .partition(|candidate| candidate.is_downloads());
        if engine.downloader().is_none() {
            let body = format!(
                "{} folder(s) found with no matching service record",
                bold(n, library.len())
            );
            n.summary(TITLE, &body, Level::Success);
            return;
        }
        // Leftovers in download folders are what download tiering can leave behind - a
        // download removed without its files, a move that didn't finish - so they're called
        // out on their own.
        let body = format!(
            "{} folder(s) in library folders and {} item(s) in download folders found with no matching service record",
            bold(n, library.len()),
            bold(n, downloads.len())
        );
        let level = if downloads.is_empty() {
            Level::Success
        } else {
            Level::Warning
        };
        n.summary(TITLE, &body, level);
        for orphan in downloads {
            let body = format!(
                "{} ({}) in {}",
                n.code(&orphan.path),
                n.bold(&gb(orphan.size_bytes)),
                n.bold(&orphan.tier_name)
            );
            let title = format!("Orphaned download {}", paths::base(&orphan.path));
            n.item(&title, &body, Level::Warning);
        }
    }
}

pub(super) fn bold(n: &Notifier, count: usize) -> String {
    n.bold(&count.to_string())
}

/// Every service whose content counts as known to an orphan scan.
pub(super) fn orphan_sources(engine: &Engine) -> orphans::Sources {
    orphans::Sources {
        radarr: engine.radarr.clone(),
        sonarr: engine.sonarr.clone(),
        lidarr: engine.lidarr.clone(),
        media_libraries: engine.media_libraries.clone(),
        downloaders: engine.downloaders.clone(),
        client: engine.config.torrents.client,
    }
}

/// Reads everything the Plan page does, and reports how the cold tiers are doing: a health
/// check, which moves nothing.
fn rescan(engine: &Engine, n: &Notifier, now: Time) -> anyhow::Result<()> {
    let inventory = engine.build_inventory(now)?;
    let (mut lines, mut failures) = (Vec::new(), 0);
    for cold in inventory.storage.cold_paths() {
        let (name, path) = (&cold.tier.name, n.code(&cold.path));
        match &cold.usage {
            Ok(usage) => {
                let used = format!("{} used", n.bold(&format!("{:.1}%", usage.used_percent)));
                lines.push(format!("{} ({path}): {used}", n.bold(name)));
                n.item(name, &used, Level::Info);
            }
            Err(err) => {
                failures += 1;
                let err = n.code(err);
                lines.push(format!("{} ({path}): {err}", n.bold(name)));
                n.item(
                    &format!("{name} unavailable"),
                    &format!("{path}: {err}"),
                    Level::Failure,
                );
            }
        }
    }
    if lines.is_empty() {
        n.summary(
            "Cold storage check finished",
            "No cold tiers configured.",
            Level::Info,
        );
    } else if failures > 0 {
        let title = format!("Cold storage check: {failures} issue(s)");
        n.summary(&title, &n.join_lines(&lines), Level::Warning);
    } else {
        n.summary(
            "Cold storage check finished",
            &n.join_lines(&lines),
            Level::Success,
        );
    }
    Ok(())
}
