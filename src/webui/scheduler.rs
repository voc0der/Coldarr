//! When Coldarr runs its tasks by itself, and the page that sets it. What the tasks do is in
//! [`super::tasks`], [`super::downloads`] and [`super::removal`].

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

use askama::Template;
use serde::{Deserialize, Serialize};

use super::web::{Request, Response};
use super::{Nav, Server, filters};
use crate::config::{MediaServer, SchedulerConfig};
use crate::scheduler::{Schedule, Unit, Weekday, omitted_on, parse_omit_days};
use crate::store::FileStore;
use crate::time::{Time, parse_duration};
use crate::{env, logf};

/// Something Coldarr can run on a schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Task {
    ScanCutoffs,
    RunPlan,
    RescanCold,
    RefreshLinks,
    ScanOrphans,
    ScanTrackers,
    ExpireSeeds,
    RunTorrentPlan,
}

impl Task {
    /// In the order they run when several are due at once: cutoffs before the plan that
    /// goes by them, and trackers before the downloads tasks that do.
    pub const ALL: [Task; 8] = [
        Task::ScanCutoffs,
        Task::RunPlan,
        Task::RescanCold,
        Task::RefreshLinks,
        Task::ScanOrphans,
        Task::ScanTrackers,
        Task::ExpireSeeds,
        Task::RunTorrentPlan,
    ];

    /// The library's tasks as the page lists them, and then the downloads'.
    const LIBRARY: [Task; 5] = [
        Task::RunPlan,
        Task::RescanCold,
        Task::RefreshLinks,
        Task::ScanCutoffs,
        Task::ScanOrphans,
    ];
    const DOWNLOADS: [Task; 3] = [Task::ScanTrackers, Task::ExpireSeeds, Task::RunTorrentPlan];

    fn find(key: &str) -> Option<Task> {
        Task::ALL.into_iter().find(|task| task.key() == key)
    }

    /// Its name in the page's forms, and in the file of when each last ran.
    pub fn key(self) -> &'static str {
        match self {
            Task::ScanCutoffs => "scan_cutoffs",
            Task::RunPlan => "run_plan",
            Task::RescanCold => "rescan_cold",
            Task::RefreshLinks => "refresh_links",
            Task::ScanOrphans => "scan_orphans",
            Task::ScanTrackers => "scan_trackers",
            Task::ExpireSeeds => "expire_seeds",
            Task::RunTorrentPlan => "run_torrent_plan",
        }
    }

    /// Its name in the log.
    pub fn log_name(self) -> &'static str {
        match self {
            Task::ScanCutoffs => "scan-quality-cutoffs",
            Task::RunPlan => "run-plan",
            Task::RescanCold => "rescan-cold-storage",
            Task::RefreshLinks => "refresh-links-cache",
            Task::ScanOrphans => "scan-orphaned-storage",
            Task::ScanTrackers => "scan-torrent-trackers",
            Task::ExpireSeeds => "expire-seeds",
            Task::RunTorrentPlan => "run-torrent-plan",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Task::ScanCutoffs => "Scan Quality Cutoffs",
            Task::RunPlan => "Run the Plan",
            Task::RescanCold => "Rescan Cold Storage",
            Task::RefreshLinks => "Refresh Links Cache",
            Task::ScanOrphans => "Scan for Orphaned Storage",
            Task::ScanTrackers => "Scan Torrent Trackers",
            Task::ExpireSeeds => "Remove Finished Seeds",
            Task::RunTorrentPlan => "Move Settled Downloads",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Task::ScanCutoffs => {
                r#"Checks which movies/series have a file that doesn't meet its quality profile's upgrade cutoff, so scoring can keep those on hot storage (Radarr/Sonarr are still going to replace that file). This calls Radarr/Sonarr's own wanted/cutoff lookup, which can be slow on a large library - that's exactly why it only ever runs here, on a schedule (or via "Scan now" below), never live on a Dashboard/Plan page view. Until this has run at least once, every item is treated as cutoff-met."#
            }
            Task::RunPlan => {
                r#"Builds a fresh plan using your current policy and executes it - identical to clicking "Apply this plan" yourself, just unattended. Always scans quality cutoffs first (see "Scan Quality Cutoffs" below) so it acts on current data, even if that schedule is off."#
            }
            Task::RescanCold => {
                "Refreshes disk usage and Radarr/Sonarr's library for your cold tiers only, and reports what it finds - a health check, not a move."
            }
            Task::RefreshLinks => {
                r#"Refreshes the Radarr, Sonarr and media server lookups behind the Plan/History pages' Links column, so opening those pages never waits on a live media server (and, for History, Radarr/Sonarr) call. This is reference data that almost never changes - until this has run at least once (or you click "Refresh now" below), the Links column just won't show anything yet."#
            }
            Task::ScanOrphans => {
                r#"Walks your configured tier paths on disk looking for folders that no longer correspond to anything Radarr, Sonarr, Lidarr, your media server, or your download client still tracks, and reports them on the Orphaned Storage page (linked from Storage tiers) - and, with a download client connected, every file and folder in the download folders it doesn't know about. This is a filesystem walk, which can be slow on a large or slow cold tier - that's why it only ever runs here, on a schedule (or via "Scan now" below), never live on a page view."#
            }
            Task::ScanTrackers => {
                r#"Looks up which trackers each download announces to, so its seeding requirement (Settings > Downloads) can be worked out. That takes a request for each download, so this only ever runs here, on a schedule (or via "Scan now" below), and only looks up downloads it hasn't seen before. Until a download's trackers have been scanned, it never counts as done seeding."#
            }
            Task::ExpireSeeds => {
                "Scans trackers, then reports or removes downloads whose seeding is done - whichever the removal mode under Settings > Downloads says (it's off until you choose). Every run that removes anything sends a summary naming what went, whether or not notifications are verbose."
            }
            Task::RunTorrentPlan => {
                r#"Moves downloads that have finished and sat on the download drive for the settle time to seed storage, one at a time, and gives each the seed label once it has landed - identical to clicking "Move these downloads" on the Downloads page, just unattended. Runs after Run the Plan by default; the two never run at once."#
            }
        }
    }

    /// What the button that runs it by hand says. Only tasks that fill in something Coldarr
    /// shows or goes by have one: every schedule is off to begin with, and even once on
    /// waits for its first slot, so without it the Links column would stay empty, cutoffs
    /// unprotected and the Orphaned Storage page blank until then.
    pub fn run_now_label(self) -> Option<&'static str> {
        match self {
            Task::RefreshLinks => Some("Refresh now"),
            Task::ScanCutoffs | Task::ScanOrphans | Task::ScanTrackers => Some("Scan now"),
            _ => None,
        }
    }

    pub fn schedule(self, config: &SchedulerConfig) -> &Schedule {
        match self {
            Task::ScanCutoffs => &config.scan_cutoffs,
            Task::RunPlan => &config.run_plan,
            Task::RescanCold => &config.rescan_cold,
            Task::RefreshLinks => &config.refresh_links,
            Task::ScanOrphans => &config.scan_orphans,
            Task::ScanTrackers => &config.scan_trackers,
            Task::ExpireSeeds => &config.expire_seeds,
            Task::RunTorrentPlan => &config.run_torrent_plan,
        }
    }

    pub fn schedule_mut(self, config: &mut SchedulerConfig) -> &mut Schedule {
        match self {
            Task::ScanCutoffs => &mut config.scan_cutoffs,
            Task::RunPlan => &mut config.run_plan,
            Task::RescanCold => &mut config.rescan_cold,
            Task::RefreshLinks => &mut config.refresh_links,
            Task::ScanOrphans => &mut config.scan_orphans,
            Task::ScanTrackers => &mut config.scan_trackers,
            Task::ExpireSeeds => &mut config.expire_seeds,
            Task::RunTorrentPlan => &mut config.run_torrent_plan,
        }
    }
}

/// When one task last ran, kept in a file so a restart never changes when it next does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Timing {
    /// What its schedule counts from. Running resets it, and so can arming (see
    /// [`Schedule::arm`]), which only ever moves it when the task would otherwise start on
    /// the spot.
    #[serde(skip_serializing_if = "never")]
    pub anchor: Time,
    /// For the page to show. Only really running sets it, so the page never claims a task
    /// ran when its schedule was just saved.
    #[serde(skip_serializing_if = "never")]
    pub last_ran: Time,
}

fn never(time: &Time) -> bool {
    time.is_zero()
}

/// Every task's [`Timing`], by its key.
pub(super) type Timings = FileStore<BTreeMap<String, Timing>>;

impl Server {
    /// Starts checking for tasks that are due. All of them are off by default, so on a fresh
    /// install this just ticks.
    pub fn start_scheduler(self: &Arc<Self>) {
        self.arm_all(Time::now());
        let interval = env::lookup("COLDARR_SCHEDULER_TICK_INTERVAL");
        let interval = interval.and_then(|interval| parse_duration(&interval));
        let interval = interval
            .filter(|i| !i.is_zero())
            .unwrap_or(Duration::from_secs(60));
        let server = self.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(interval);
                server.tick(Time::now());
            }
        });
    }

    /// Has every schedule continue from where it was. A slot that went by while Coldarr
    /// wasn't running is skipped, not made up for.
    pub(super) fn arm_all(&self, now: Time) {
        let config = self.config();
        for task in Task::ALL {
            self.arm(task, task.schedule(&config.scheduler), now);
        }
    }

    fn arm(&self, task: Task, schedule: &Schedule, now: Time) {
        self.set_timing(task, |timing| {
            timing.anchor = schedule.arm(timing.anchor, &now.local())
        });
    }

    /// Records that a task really ran.
    pub(super) fn record_ran(&self, task: Task, at: Time) {
        self.set_timing(task, |timing| {
            *timing = Timing {
                anchor: at,
                last_ran: at,
            }
        });
    }

    pub(super) fn timing(&self, task: Task) -> Timing {
        self.timings
            .get()
            .get(task.key())
            .copied()
            .unwrap_or_default()
    }

    /// A failure to save is only logged: what's in memory is still right for as long as
    /// Coldarr runs, and a task that ran mustn't count as failed because of it.
    fn set_timing(&self, task: Task, change: impl FnOnce(&mut Timing)) {
        let saved = self.timings.update_if(|timings| {
            let before = timings.get(task.key()).copied().unwrap_or_default();
            let mut after = before;
            change(&mut after);
            if after != before {
                timings.insert(task.key().to_string(), after);
            }
            after != before
        });
        if let Err(err) = saved {
            logf!("scheduler: {err:#} - a restart may change when tasks next run");
        }
    }

    /// Runs whatever is due.
    pub(super) fn tick(&self, now: Time) {
        let config = self.config();
        let clock = now.local();
        if omitted_on(&config.scheduler.weekly_omit_days, &clock) {
            return;
        }
        for task in Task::ALL {
            if !task
                .schedule(&config.scheduler)
                .due(self.timing(task).anchor, &clock)
            {
                continue;
            }
            // A bug in one task shouldn't end every schedule without a word.
            if catch_unwind(AssertUnwindSafe(|| self.run_scheduled(task, now))).is_err() {
                logf!(
                    "scheduler: {} ended unexpectedly - its error is above",
                    task.log_name()
                );
            }
        }
    }
}

#[derive(Template)]
#[template(path = "settings_scheduler.html")]
struct SchedulerPage {
    nav: Nav,
    saved: Option<String>,
    omit_days: Vec<(Weekday, bool)>,
    omit_error: Option<anyhow::Error>,
    library: Vec<ScheduleForm>,
    downloads: Vec<ScheduleForm>,
}

struct ScheduleForm {
    task: Task,
    schedule: Schedule,
    last_ran: Time,
    /// Whether Jellyfin's user data is restored once a plan has run, if Jellyfin is the media
    /// server in use. That belongs to [`Task::RunPlan`] alone, whose form it's part of so that both are saved together.
    restore_user_data: Option<bool>,
    error: Option<anyhow::Error>,
}

const WEEKDAYS: [Weekday; 7] = [
    Weekday::Sunday,
    Weekday::Monday,
    Weekday::Tuesday,
    Weekday::Wednesday,
    Weekday::Thursday,
    Weekday::Friday,
    Weekday::Saturday,
];

impl SchedulerPage {
    fn form(&mut self, task: Task) -> &mut ScheduleForm {
        let mut forms = self.library.iter_mut().chain(&mut self.downloads);
        forms
            .find(|form| form.task == task)
            .expect("every task has a form")
    }
}

impl Server {
    fn scheduler_data(&self) -> SchedulerPage {
        let config = self.config();
        let jellyfin = config.media_server == MediaServer::Jellyfin;
        let config = &config.scheduler;
        let form = |task: Task| ScheduleForm {
            task,
            schedule: task.schedule(config).clone(),
            last_ran: self.timing(task).last_ran,
            restore_user_data: (task == Task::RunPlan && jellyfin)
                .then_some(config.start_userdata_restore_after_move),
            error: None,
        };
        let chosen = |day: Weekday| (day.clone(), config.weekly_omit_days.contains(&day));
        SchedulerPage {
            nav: self.nav(),
            saved: None,
            omit_days: WEEKDAYS.map(chosen).into(),
            omit_error: None,
            library: Task::LIBRARY.map(form).into(),
            downloads: Task::DOWNLOADS.map(form).into(),
        }
    }

    pub(super) fn scheduler_page(&self) -> Response {
        Response::page(&self.scheduler_data())
    }

    pub(super) fn save_omit_days(&self, request: &Request) -> Response {
        let chosen = request.fields("omit_days");
        let chosen: Vec<&str> = chosen.iter().map(String::as_str).collect();
        let saved = parse_omit_days(&chosen).and_then(|days| {
            self.update_config(|config| {
                config.scheduler.weekly_omit_days = days;
                Ok(())
            })
        });
        let mut page = self.scheduler_data();
        match saved {
            Ok(()) => page.saved = Some("Weekly omit days saved.".into()),
            Err(err) => {
                page.omit_error = Some(err);
                for (day, checked) in &mut page.omit_days {
                    *checked = chosen.contains(&day.as_str());
                }
            }
        }
        Response::page(&page)
    }

    pub(super) fn save_schedule(&self, request: &Request) -> Response {
        let Some(task) = Task::find(&request.param) else {
            return Response::not_found();
        };
        let schedule = Schedule {
            enabled: request.checked("enabled"),
            unit: Unit::from(request.field("unit").as_str()),
            every: request.field("every").parse().unwrap_or(0),
            at: request.field("at"),
        };
        let restorable =
            task == Task::RunPlan && self.config().media_server == MediaServer::Jellyfin;
        let restore_user_data =
            restorable.then(|| request.checked("start_userdata_restore_after_move"));

        let save = || {
            schedule.validate()?;
            self.update_config(|config| {
                task.schedule_mut(&mut config.scheduler)
                    .clone_from(&schedule);
                if let Some(restore) = restore_user_data {
                    config.scheduler.start_userdata_restore_after_move = restore;
                }
                Ok(())
            })
        };
        let saved = save();
        if saved.is_ok() {
            self.arm(task, &schedule, Time::now());
        }

        let mut page = self.scheduler_data();
        match saved {
            Ok(()) => page.saved = Some("Schedule saved.".into()),
            Err(err) => {
                let form = page.form(task);
                form.schedule = schedule;
                form.restore_user_data = restore_user_data;
                form.error = Some(err);
            }
        }
        Response::page(&page)
    }

    pub(super) fn run_task_now(&self, request: &Request) -> Response {
        let task = Task::find(&request.param).filter(|task| task.run_now_label().is_some());
        let Some(task) = task else {
            return Response::not_found();
        };
        let done = self.refresh_now(task);
        let mut page = self.scheduler_data();
        match done {
            Ok(done) => page.saved = Some(done),
            Err(err) => page.form(task).error = Some(err),
        }
        Response::page(&page)
    }
}
