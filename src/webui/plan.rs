use std::sync::Arc;

use anyhow::bail;
use askama::Template;

use super::links::Link;
use super::runs::{ApplyRun, ApplyStatus};
use super::web::Response;
use super::{Nav, Server, filters};
use crate::diskusage::gb;
use crate::engine::{Engine, Inventory};
use crate::jellyfin::USER_DATA_RESTORE_TASK_KEY;
use crate::logf;
use crate::mover;
use crate::planner::{MoveEntry, Plan};
use crate::report::{UsageChange, usage_changes};
use crate::time::Time;

#[derive(Template)]
#[template(path = "plan.html")]
struct PlanPage {
    nav: Nav,
    /// The apply under way, or the one that just finished.
    run: Option<ApplyStatus>,
    /// `None` while an apply is running: a preview next to its progress would be misleading,
    /// since the numbers wouldn't match what's really happening.
    preview: Option<anyhow::Result<Preview>>,
}

/// A dry run.
struct Preview {
    entries: Vec<(MoveEntry, Vec<Link>)>,
    total_size: String,
    usage: Vec<UsageChange>,
    warnings: Vec<String>,
}

impl Server {
    pub(super) fn plan_page(&self) -> Response {
        self.show_plan(None)
    }

    /// Shows the page, with `error` in place of the preview if there is one.
    fn show_plan(&self, error: Option<anyhow::Error>) -> Response {
        let run = self.library_run_status();
        let preview = match error {
            Some(error) => Some(Err(error)),
            None if run.as_ref().is_some_and(|run| run.running) => None,
            None => Some(self.preview_plan()),
        };
        Response::page(&PlanPage {
            nav: self.nav(),
            run,
            preview,
        })
    }

    fn preview_plan(&self) -> anyhow::Result<Preview> {
        let engine = self.engine()?;
        // A plan made while Radarr/Sonarr or qBittorrent are still carrying out earlier moves
        // is built from mid-move disk numbers: it will happily propose filling a drive whose
        // free space is already spoken for. It's refused rather than shown with a caveat, as
        // acting on one is exactly how drives get overfilled.
        if let Some(busy) = engine.moves_in_flight()? {
            bail!(busy);
        }
        engine.check_storage()?;

        let now = Time::now();
        let inventory = engine.build_inventory(now)?;
        let plan = engine.build_plan(&inventory, now);
        let before = inventory.storage.usable_usage();
        let total: i64 = plan.entries.iter().map(|entry| entry.item.size_bytes).sum();
        let links = self.links();
        let link = |entry: MoveEntry| {
            let item = &entry.item;
            let links = links.of(item.arr_app, &item.title_slug, &item.path);
            (entry, links)
        };
        Ok(Preview {
            usage: usage_changes(&before, &plan.final_usage, &inventory.tiers),
            entries: plan.entries.into_iter().map(link).collect(),
            total_size: gb(total),
            warnings: [inventory.warnings, plan.warnings].concat(),
        })
    }

    /// Builds a fresh plan and starts carrying it out in the background, then shows how it's
    /// going. It never waits for the moves themselves.
    pub(super) fn apply_plan(&self) -> Response {
        if self.applying() {
            return Response::see_other("/plan");
        }
        let start = || {
            let engine = self.engine()?;
            let now = Time::now();
            let inventory = engine.build_inventory(now)?;
            let plan = engine.build_plan(&inventory, now);
            if !plan.entries.is_empty() {
                self.start_library_run(engine, &inventory, &plan, false)?;
            }
            Ok(())
        };
        match start() {
            Ok(()) => Response::see_other("/plan"),
            Err(err) => self.show_plan(Some(err)),
        }
    }

    /// Starts a plan's moves - for the Apply button, and the scheduled task. Once they're
    /// done, Jellyfin is brought up to date with whatever moved. With `restore_user_data`,
    /// its user-data restore is started after that: once, when the complete plan is through
    /// and Jellyfin has found every moved item at its new path.
    pub(super) fn start_library_run(
        &self,
        engine: Engine,
        inventory: &Inventory,
        plan: &Plan,
        restore_user_data: bool,
    ) -> anyhow::Result<Arc<ApplyRun<MoveEntry>>> {
        let lock = self.begin_apply(&engine)?;
        let (follow_up, dates) = engine.start_jellyfin_follow_up(plan);
        if let Err(err) = dates {
            logf!(
                "webui: reading Jellyfin's date added for the planned items failed, so some moved items will show as newly added: {err:#}"
            );
        }
        let volumes = inventory.storage.volume_of();
        let mover = engine.arr_mover(follow_up.as_ref());
        let progress = mover::run(mover, &plan.entries, &volumes, engine.move_options());

        let run = ApplyRun::follow(progress, lock, String::new(), move |_, result| {
            if result.moved().next().is_none() {
                return;
            }
            if let Err(err) = engine.notify_jellyfin_moved(result.moved(), follow_up.as_deref()) {
                logf!("webui: jellyfin update after apply failed: {err:#}");
                return;
            }
            if restore_user_data {
                start_user_data_restore(&engine);
            }
        });
        self.runs.lock().unwrap().library = Some(run.clone());
        Ok(run)
    }

    fn library_run_status(&self) -> Option<ApplyStatus> {
        let run = self.runs.lock().unwrap().library.clone()?;
        ApplyStatus::library(&run, Time::now())
    }

    pub(super) fn plan_run_status(&self) -> Response {
        ApplyStatus::respond(self.library_run_status())
    }
}

fn start_user_data_restore(engine: &Engine) {
    let Some(jellyfin) = &engine.jellyfin else {
        logf!(
            "webui: cannot start Jellyfin user-data restore after apply: Jellyfin connection is not configured or enabled"
        );
        return;
    };
    if let Err(err) = jellyfin.start_scheduled_task(USER_DATA_RESTORE_TASK_KEY) {
        logf!("webui: starting Jellyfin user-data restore after apply failed: {err:#}");
    }
}
