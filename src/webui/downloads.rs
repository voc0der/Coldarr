use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{anyhow, bail};
use askama::Template;

use super::dashboard::DownloadCounts;
use super::removal::{RemovalResult, removal_list};
use super::runs::{ApplyRun, ApplyStatus};
use super::tasks::{Halt, bold};
use super::web::Response;
use super::{Nav, Server, filters};
use crate::config::RemovalMode;
use crate::diskusage::gb;
use crate::engine::{DownloadsInventory, Engine};
use crate::history::{DownloadAction, DownloadEvent};
use crate::logf;
use crate::mover;
use crate::notify::{Level, Notifier};
use crate::report::{UsageChange, usage_changes};
use crate::time::Time;
use crate::torrents::{HeldRemoval, MoveEntry, Plan, Relabel, Removal, State};

/// How much of the downloads' history the page shows.
const RECENT_EVENTS: usize = 20;

/// Why there are no downloads to work with.
pub(super) fn not_set_up(engine: &Engine) -> anyhow::Error {
    anyhow!(
        "download tiering needs {} connected and at least one downloads tier",
        engine.config.torrents.client.title()
    )
}

#[derive(Template)]
#[template(path = "downloads.html")]
struct DownloadsPage {
    nav: Nav,
    /// What a click on "Remove these now" did, shown once.
    removal: RemovalResult,
    /// The run under way, or the one that just finished.
    run: Option<ApplyStatus>,
    /// `None` while a run is under way, as on the Plan page.
    preview: Option<anyhow::Result<Preview>>,
    recent: Vec<DownloadEvent>,
}

/// A dry run, and why whatever isn't in it isn't.
struct Preview {
    moves: Vec<MoveEntry>,
    relabels: Vec<Relabel>,
    total_size: String,
    usage: Vec<UsageChange>,
    warnings: Vec<String>,
    counts: DownloadCounts,
    held: Vec<Held>,
    next_settled: Option<Time>,
    seeds: Seeds,
    now: Time,
}

/// A download that isn't moving, or that got to seed storage with something left to say.
struct Held {
    name: String,
    parked: bool,
    reason: String,
}

/// What's done seeding, and what removal would do about it.
struct Seeds {
    mode: RemovalMode,
    done: usize,
    plan: anyhow::Result<RemovalPreview>,
}

struct RemovalPreview {
    removals: Vec<Removal>,
    /// The removals as "Remove these now" sends them back - see [`removal_list`].
    list: String,
    deferred: usize,
    held: Vec<HeldRemoval>,
}

impl Seeds {
    fn any(&self) -> bool {
        let planned = |plan: &RemovalPreview| !plan.removals.is_empty() || !plan.held.is_empty();
        self.done > 0 || self.plan.as_ref().map_or(true, planned)
    }
}

impl Preview {
    /// How long ago a download finished, in days or hours.
    fn ago(&self, time: &Time) -> String {
        if time.is_zero() {
            return "-".into();
        }
        match self.now.since(*time).as_hours() {
            hours @ 48.. => format!("{} days ago", hours / 24),
            hours => format!("{hours} hours ago"),
        }
    }
}

/// Every name once, in order: cross-seeds usually share theirs.
fn names(event: &DownloadEvent) -> String {
    let mut seen = BTreeSet::new();
    let names = event.names.iter().filter(|name| seen.insert(*name));
    names.map(String::as_str).collect::<Vec<_>>().join(", ")
}

impl Server {
    pub(super) fn downloads_page(&self) -> Response {
        let removal = self.runs.lock().unwrap().removal.take();
        self.show_downloads(None, removal.unwrap_or_default())
    }

    /// Shows the page, with `error` in place of the preview if there is one.
    fn show_downloads(&self, error: Option<anyhow::Error>, removal: RemovalResult) -> Response {
        let run = self.downloads_run_status();
        let running = run.as_ref().is_some_and(|run| run.running);
        let (preview, recent) = match self.engine() {
            Ok(engine) => {
                let preview = match error {
                    Some(error) => Some(Err(error)),
                    None if running => None,
                    None => Some(preview(&engine)),
                };
                (preview, engine.download_log.recent(RECENT_EVENTS))
            }
            Err(err) => (Some(Err(error.unwrap_or(err))), Vec::new()),
        };
        Response::page(&DownloadsPage {
            nav: self.nav(),
            removal,
            run,
            preview,
            recent,
        })
    }

    /// Builds a fresh plan and starts carrying it out in the background, then shows how it's
    /// going.
    pub(super) fn apply_downloads(&self) -> Response {
        if self.applying() {
            return Response::see_other("/downloads");
        }
        let start = || {
            let engine = self.engine()?;
            if !engine.downloads_enabled() {
                bail!(not_set_up(&engine));
            }
            let inventory = engine.build_downloads_inventory(Time::now(), true)?;
            let plan = engine.build_downloads_plan(&inventory);
            if !plan.entries.is_empty() || !plan.relabels.is_empty() {
                self.start_downloads_run(&engine, &inventory, &plan)?;
            }
            Ok(())
        };
        match start() {
            Ok(()) => Response::see_other("/downloads"),
            Err(err) => self.show_downloads(Some(err), RemovalResult::default()),
        }
    }

    /// Starts a plan's moves, for the Move button and the scheduled task: strictly one at a
    /// time, each confirmed finished and labeled before the next begins. Downloads already
    /// on seed storage that only need the label get it after that.
    fn start_downloads_run(
        &self,
        engine: &Engine,
        inventory: &DownloadsInventory,
        plan: &Plan,
    ) -> anyhow::Result<Arc<ApplyRun<MoveEntry>>> {
        let lock = self.begin_apply(engine)?;
        let (mover, labeler) = (engine.torrent_mover()?, engine.torrent_mover()?);
        let volumes = inventory.storage.volume_of();
        let options = engine.downloads_move_options();
        let progress = mover::run(mover, &plan.entries, &volumes, options);

        let relabels = plan.relabels.clone();
        let note = match relabels.len() {
            0 => String::new(),
            count => format!(
                "Once the moves are done, {count} download(s) already on seed storage get the seed label."
            ),
        };
        let run = ApplyRun::follow(progress, lock, note, move |run, _| {
            let mut failed = Vec::new();
            for (done, relabel) in relabels.iter().enumerate() {
                if let Err(err) = labeler.relabel(relabel) {
                    logf!("webui: {err:#}");
                    failed.push(format!("{err:#}"));
                }
                let mut note = format!(
                    "Relabeled {} of {} download(s) already on seed storage.",
                    done + 1 - failed.len(),
                    relabels.len()
                );
                if !failed.is_empty() {
                    note += &format!(" Failed: {}", failed.join("; "));
                }
                run.set_note(note);
            }
        });
        self.runs.lock().unwrap().downloads = Some(run.clone());
        Ok(run)
    }

    fn downloads_run_status(&self) -> Option<ApplyStatus> {
        let run = self.runs.lock().unwrap().downloads.clone()?;
        ApplyStatus::downloads(&run, Time::now())
    }

    pub(super) fn downloads_run_partial(&self) -> Response {
        ApplyStatus::respond(self.downloads_run_status())
    }

    /// The scheduled counterpart of the Move button, following the same rules as the
    /// library's for when a tick is skipped and when it counts as the run.
    pub(super) fn scheduled_downloads_plan(&self, n: &Notifier, now: Time) -> Result<(), Halt> {
        const FAILED: &str = "Scheduled downloads move failed";
        let engine = self.idle_engine(FAILED)?;
        if !engine.downloads_enabled() {
            return Err(Halt::Failed(FAILED, not_set_up(&engine)));
        }
        self.wait_for_moves(&engine)?;
        engine
            .check_storage()
            .map_err(|err| Halt::Failed("Scheduled downloads move refused", err))?;

        let inventory = engine
            .build_downloads_inventory(now, true)
            .map_err(|err| Halt::Failed(FAILED, err))?;
        let plan = engine.build_downloads_plan(&inventory);
        let warnings = [&inventory.warnings[..], &plan.warnings[..]].concat();
        if plan.entries.is_empty() && plan.relabels.is_empty() {
            let mut body =
                "No settled download is clear to move, with room on seed storage.".to_string();
            let mut level = Level::Info;
            if !warnings.is_empty() {
                body += &format!(" {}", n.join_lines(&warnings));
                level = Level::Warning;
            }
            n.summary("Scheduled downloads move: nothing to move", &body, level);
            return Ok(());
        }
        // Most likely something else holds the mover lock, as for the library's.
        let run = self
            .start_downloads_run(&engine, &inventory, &plan)
            .map_err(|err| Halt::Retry(format!("{err:#}")))?;

        let n = n.clone();
        std::thread::spawn(move || {
            run.wait();
            let result = run.progress.snapshot();
            let (moved, failed) = (result.moved().count(), result.failed().count());
            let clean = failed == 0 && warnings.is_empty();
            let level = if clean {
                Level::Success
            } else {
                Level::Warning
            };
            let mut body = format!("moved {}, failed {}", bold(&n, moved), bold(&n, failed));
            let note = run.note();
            if !note.is_empty() {
                body += &format!(" - {note}");
            }
            if !warnings.is_empty() {
                let count = warnings.len();
                body += &format!(" - {count} warning(s), see the Downloads page");
            }
            n.summary("Scheduled downloads move finished", &body, level);
            for moved in result.moved() {
                let to = &moved.entry;
                let body = format!("to {} ({})", n.bold(&to.to_tier), n.code(&to.location));
                n.item(&format!("Moved {}", to.name), &body, Level::Success);
            }
            for failed in result.failed() {
                let title = format!("Failed to move {}", failed.entry.name);
                n.item(&title, &n.code(&failed.error), Level::Failure);
            }
            for warning in &warnings {
                n.item("Downloads warning", warning, Level::Warning);
            }
        });
        Ok(())
    }
}

/// The dry run - refused outright, as the Plan page's is, while anything is still moving or
/// a drive is missing, since a plan built then would be built on bad numbers.
fn preview(engine: &Engine) -> anyhow::Result<Preview> {
    if !engine.downloads_enabled() {
        bail!(
            "Download tiering needs {} connected and at least one downloads tier - set them up under Settings > Connections and Settings > Storage tiers.",
            engine.config.torrents.client.title()
        );
    }
    if let Some(busy) = engine.moves_in_flight()? {
        bail!(busy);
    }
    engine.check_storage()?;

    let now = Time::now();
    let inventory = engine.build_downloads_inventory(now, true)?;
    let plan = engine.build_downloads_plan(&inventory);
    let before = inventory.storage.usable_usage();
    let total: i64 = plan.entries.iter().map(|entry| entry.size_bytes).sum();

    let downloads = &inventory.downloads;
    let held = downloads.iter().filter(|download| match download.state {
        State::Held => true,
        State::Parked => !download.reason.is_empty(),
        _ => false,
    });
    let held = held.map(|download| Held {
        name: download.torrent.name.clone(),
        parked: download.state == State::Parked,
        reason: download.reason.clone(),
    });
    let waiting = downloads
        .iter()
        .filter(|download| download.state == State::Waiting);

    let mode = engine.config.torrents.removal.effective_mode();
    let done = downloads.iter().filter(|download| {
        download.tier_path().is_some()
            && !matches!(download.state, State::Ignored | State::Active)
            && download.seeding.met()
    });
    let removals = engine.plan_removals(&inventory).map(|plan| RemovalPreview {
        list: removal_list(&plan.removals),
        removals: plan.removals,
        deferred: plan
            .deferred
            .iter()
            .map(|removal| removal.hashes.len())
            .sum(),
        held: plan.held,
    });
    Ok(Preview {
        usage: usage_changes(&before, &plan.final_usage, &inventory.tiers),
        counts: DownloadCounts::of(&inventory),
        held: held.collect(),
        next_settled: waiting.map(|download| download.settled_at).min(),
        seeds: Seeds {
            mode,
            done: done.count(),
            plan: removals,
        },
        moves: plan.entries,
        relabels: plan.relabels,
        total_size: gb(total),
        warnings: [inventory.warnings, plan.warnings].concat(),
        now,
    })
}
