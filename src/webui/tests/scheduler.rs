use jiff::SignedDuration;
use jiff::civil::date;
use jiff::tz::TimeZone;

use super::*;
use crate::linkcache;
use crate::logging::capture;
use crate::scheduler::{Schedule, Unit, Weekday};
use crate::testserver::Server as Fake;
use crate::time::Time;
use crate::webui::scheduler::{Task, Timing};

fn hourly() -> Schedule {
    Schedule {
        enabled: true,
        unit: Unit::Hourly,
        every: 1,
        ..Schedule::default()
    }
}

fn daily(every: i64, at: &str) -> Schedule {
    Schedule {
        enabled: true,
        unit: Unit::Daily,
        every,
        at: at.into(),
    }
}

/// A time on a September day, which is far from any clock change.
fn sept(day: i8, hour: i8, minute: i8) -> Time {
    let local = date(2026, 9, day).at(hour, minute, 0, 0);
    Time::from(&local.to_zoned_datetime(TimeZone::system()).unwrap())
}

impl Setup {
    fn schedule(&mut self, task: Task, schedule: Schedule) {
        *task.schedule_mut(&mut self.config.scheduler) = schedule;
    }

    /// A library that plans hourly.
    fn planning() -> (Setup, Radarr, Apprise) {
        let (mut setup, radarr) = Setup::library();
        setup.schedule(Task::RunPlan, hourly());
        let apprise = setup.apprise();
        (setup, radarr, apprise)
    }
}

impl Site {
    fn ran(&self, task: Task) -> Time {
        self.server.timing(task).last_ran
    }

    /// Stops Coldarr, and starts it again at `now`.
    fn restart(self, now: Time) -> Site {
        let config = Config::clone(&self.server.config());
        let folder = self.dir.path().to_str().unwrap();
        let connections = secrets::Store::load_or_create(folder).unwrap();
        let server = Server::new(&self.server.config_path, config, connections).unwrap();
        server.arm_all(now);
        Site { server, ..self }
    }
}

fn schedule_of(site: &Site, task: Task) -> Schedule {
    task.schedule(&site.server.config().scheduler).clone()
}

#[test]
fn a_schedule_is_saved_for_its_own_task() {
    for task in Task::ALL {
        let site = Setup::new().sign_in();
        let form = [("enabled", "on"), ("unit", "hourly"), ("every", "6")];
        let page = site.submit(&format!("/settings/scheduler/{}", task.key()), &form);
        assert_has(&page, &["Schedule saved.", "Every"]);
        let saved = Config::load_for_server(&site.at("coldarr.yaml")).unwrap();
        for config in [&saved, &*site.server.config()] {
            for other in Task::ALL {
                let schedule = other.schedule(&config.scheduler);
                let saved = (schedule.enabled, &schedule.unit, schedule.every);
                assert_eq!(
                    saved == (true, &Unit::Hourly, 6),
                    other == task,
                    "{task:?}, {other:?}"
                );
            }
        }
        // Nothing has run, whatever its schedule counts from.
        assert!(site.ran(task).is_zero());
    }
}

#[test]
fn a_refused_schedule_keeps_what_was_typed() {
    for task in Task::ALL {
        let setup = Setup::new();
        // Download tasks are only shown with qBittorrent connected.
        setup.connect("qbittorrent", "http://qbittorrent:8080");
        let site = setup.sign_in();
        let (key, before) = (task.key(), schedule_of(&site, task));
        let target = format!("/settings/scheduler/{key}");
        let form = [
            ("enabled", "on"),
            ("unit", "daily"),
            ("every", "2"),
            ("at", "25:00"),
            ("start_userdata_restore_after_move", "on"),
        ];
        let page = site.submit(&target, &form);
        let typed = [
            "at must be in HH:MM form".to_string(),
            format!(r#"id="enabled-{key}" name="enabled" checked"#),
            format!(r#"id="at-{key}" name="at" value="25:00""#),
            format!(r#"id="every-{key}" name="every" min="1" value="2""#),
        ];
        assert_has(&page, &typed.each_ref().map(String::as_str));
        assert_lacks(&page, &["Schedule saved."]);
        let restore = r#"name="start_userdata_restore_after_move" checked"#;
        assert_eq!(page.contains(restore), task == Task::RunPlan);
        assert_eq!(page.matches("Scan now</button>").count(), 3);
        assert_eq!(page.matches("Refresh now</button>").count(), 1);

        for every in ["", "two", "1.5", "0"] {
            let form = [("enabled", "on"), ("unit", "hourly"), ("every", every)];
            let page = site.submit(&target, &form);
            assert_has(&page, &["every must be"]);
        }
        assert_eq!(schedule_of(&site, task), before);
        assert!(
            !site
                .server
                .config()
                .scheduler
                .start_userdata_restore_after_move
        );
    }
}

#[test]
fn only_tasks_there_are_can_be_scheduled_or_run() {
    let site = Setup::new().sign_in();
    for target in ["defrag", "defrag/run", "run_plan/run", "expire_seeds/run"] {
        let response = site.post(
            &format!("/settings/scheduler/{target}"),
            &[("enabled", "on")],
        );
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{target}");
    }
    assert_lacks(
        &site.page("/settings/scheduler"),
        &["Scan Torrent Trackers"],
    );
}

#[test]
fn a_plan_can_be_followed_by_a_restore() {
    let site = Setup::new().sign_in();
    let restore = ("start_userdata_restore_after_move", "on");
    let form = [
        ("enabled", "on"),
        ("unit", "daily"),
        ("every", "1"),
        ("at", "03:00"),
        restore,
    ];
    let page = site.submit("/settings/scheduler/run_plan", &form);
    assert_has(
        &page,
        &[r#"name="start_userdata_restore_after_move" checked"#],
    );
    assert_eq!(
        page.matches("jellyfin-plugin-restore-userdata-after-move")
            .count(),
        1
    );
    let saved = Config::load_for_server(&site.at("coldarr.yaml")).unwrap();
    assert!(saved.scheduler.start_userdata_restore_after_move);
    // Another task's form doesn't have it, so it doesn't change it.
    site.submit("/settings/scheduler/rescan_cold", &[]);
    assert!(
        site.server
            .config()
            .scheduler
            .start_userdata_restore_after_move
    );
}

#[test]
fn days_can_be_left_out() {
    let site = Setup::new().sign_in();
    let days = |days: &[&str]| {
        let form: Vec<_> = days.iter().map(|day| ("omit_days", *day)).collect();
        site.submit("/settings/scheduler/omit-days", &form)
    };
    let page = days(&["saturday", "funday"]);
    assert_has(&page, &["unknown weekday", r#"value="saturday" checked"#]);
    assert!(site.server.config().scheduler.weekly_omit_days.is_empty());

    let page = days(&["monday", "friday"]);
    assert_has(
        &page,
        &[
            "Weekly omit days saved.",
            r#"value="friday" checked"#,
            "Friday",
        ],
    );
    let saved = Config::load_for_server(&site.at("coldarr.yaml")).unwrap();
    let want = [Weekday::Monday, Weekday::Friday];
    assert_eq!(saved.scheduler.weekly_omit_days, want);
    assert_eq!(site.server.config().scheduler.weekly_omit_days, want);
}

#[test]
fn nothing_scheduled_runs_on_a_day_left_out() {
    let (mut setup, radarr) = Setup::library();
    for task in Task::ALL {
        setup.schedule(task, hourly());
    }
    setup.schedule(Task::RunPlan, daily(1, "01:00"));
    let monday = sept(7, 1, 0);
    setup.config.scheduler.weekly_omit_days = vec![Weekday::Monday];
    let site = setup.sign_in();
    site.server.tick(monday);
    assert_eq!(radarr.server.requests().len(), 0);
    for task in Task::ALL {
        assert_eq!(site.server.timing(task), Timing::default(), "{task:?}");
    }

    // The daily slot comes round again the next day it may.
    site.configure(|config| config.scheduler.scan_orphans.enabled = false);
    site.server.tick(sept(8, 0, 59));
    assert!(radarr.moves().is_empty());
    assert!(!site.ran(Task::RescanCold).is_zero());
    site.server.tick(sept(8, 1, 0));
    site.wait_for_moves();
    assert_eq!(radarr.moves().len(), 1);
    assert_eq!(site.ran(Task::RunPlan), sept(8, 1, 0));
}

/// Also proves cutoffs are scanned first, though their own schedule is off.
#[test]
fn a_due_plan_is_carried_out() {
    let (mut setup, radarr, apprise) = Setup::planning();
    setup.config.notifications.verbose = true;
    let cold = setup.at("cold");
    let site = setup.sign_in();
    let now = Time::now();
    site.server.tick(now);
    let notes = apprise.wait_for(2);
    notes[0].check(
        "success",
        "Scheduled apply finished",
        &["moved 1, failed 0"],
    );
    notes[1].check("success", "Moved Movie A", &["to cold", &cold]);
    let moves = radarr.moves();
    assert_eq!(
        (moves.len(), &moves[0]["rootFolderPath"]),
        (1, &serde_json::json!(cold))
    );
    assert_eq!(
        site.server.timing(Task::RunPlan),
        Timing {
            anchor: now,
            last_ran: now
        }
    );
    assert_eq!(site.ran(Task::ScanCutoffs), now);
    let requests: Vec<String> = radarr
        .server
        .requests()
        .into_iter()
        .map(|r| r.path)
        .collect();
    let first = |path: &str| {
        requests
            .iter()
            .position(|requested| requested == path)
            .unwrap()
    };
    assert!(first("/api/v3/wanted/cutoff") < first("/api/v3/movie/editor"));
    site.wait_for_moves();

    // The next hour there's nothing left to do, which counts as a run too.
    let next = now.plus(SignedDuration::from_hours(1));
    site.server.tick(now.plus(SignedDuration::from_mins(59)));
    assert_eq!(site.ran(Task::RunPlan), now);
    site.server.tick(next);
    apprise.wait_for(3)[2].check("info", "Scheduled apply: nothing to move", &[]);
    assert_eq!((radarr.moves().len(), site.ran(Task::RunPlan)), (1, next));
}

#[test]
fn a_scheduled_move_that_fails_is_reported() {
    let (mut setup, radarr, apprise) = Setup::planning();
    setup.config.notifications.verbose = true;
    radarr.fail("/api/v3/movie/editor");
    let site = setup.sign_in();
    site.server.tick(Time::now());
    let notes = apprise.wait_for(2);
    notes[0].check(
        "warning",
        "Scheduled apply finished",
        &["moved 0, failed 1"],
    );
    notes[1].check("failure", "Failed to move Movie A", &["500"]);
    site.wait_for_moves();
}

/// The plan's own cutoff scan is a bonus. Whatever stops it, the plan still runs.
#[test]
fn a_plan_runs_without_a_cutoff_scan() {
    for scanning in [true, false] {
        let (setup, radarr, apprise) = Setup::planning();
        radarr.fail("/api/v3/wanted/cutoff");
        let site = setup.sign_in();
        let held = scanning.then(|| site.server.busy.cutoffs.lock().unwrap());
        site.server.tick(Time::now());
        apprise.wait_for(1)[0].check("success", "Scheduled apply finished", &["moved 1"]);
        assert!(site.ran(Task::ScanCutoffs).is_zero());
        site.wait_for_moves();
        drop(held);
    }
}

/// What won't clear up by itself is reported once, and tried again when it's next due - not
/// every minute.
#[test]
fn a_plan_that_cant_be_made_is_reported_once() {
    type Break = fn(&Site, &Radarr);
    let cases: [(&str, &str, Break); 4] = [
        (
            "Scheduled apply refused",
            "storage unavailable",
            |site, _| {
                std::fs::remove_dir_all(site.at("cold")).unwrap();
            },
        ),
        ("Scheduled apply failed", "parsing history", |site, _| {
            site.break_history()
        }),
        ("Scheduled apply failed", "fetching movies", |_, radarr| {
            radarr.fail("/api/v3/movie")
        }),
        // Without Jellyfin, there's no telling which movies are favorites.
        (
            "Scheduled apply failed",
            "favorite protection could not be established",
            |site, _| {
                let gone = connection(&Fake::unreachable());
                site.server.connections.set("jellyfin", gone).unwrap();
            },
        ),
    ];
    for (title, why, break_it) in cases {
        let (setup, radarr, apprise) = Setup::planning();
        let site = setup.sign_in();
        break_it(&site, &radarr);
        let now = Time::now();
        site.server.tick(now);
        site.server.tick(now.plus(SignedDuration::from_mins(1)));
        let notes = apprise.notes();
        assert_eq!(notes.len(), 1, "{why}: {notes:?}");
        notes[0].check("failure", title, &[why]);
        assert_eq!(site.ran(Task::RunPlan), now);
        assert!(radarr.moves().is_empty() && site.server.runs.lock().unwrap().library.is_none());
    }
}

/// What does clear up by itself is waited for. That includes moves inside Radarr that an
/// earlier Coldarr process started, which nothing but Radarr knows of.
#[test]
fn a_plan_waits_its_turn() {
    let (setup, radarr, apprise) = Setup::planning();
    let site = setup.sign_in();
    let now = Time::now();
    let skipped = |why: &str| {
        site.server.tick(now);
        assert!(site.ran(Task::RunPlan).is_zero(), "{why}");
        assert!(
            radarr.moves().is_empty() && apprise.notes().is_empty(),
            "{why}"
        );
    };
    radarr.state().moving = 2;
    skipped("still moving");
    radarr.state().moving = 0;
    radarr.fail("/api/v3/command");
    skipped("not known to be idle");
    radarr.state().failing.clear();
    let lock = site.hold_lock();
    skipped("locked");
    drop(lock);

    site.server.tick(now);
    // The apply is in flight, for this process to see, until it's waited for.
    apprise.wait_for(1)[0].check("success", "Scheduled apply finished", &["moved 1"]);
    site.wait_for_moves();
    assert_eq!((radarr.moves().len(), site.ran(Task::RunPlan)), (1, now));
}

#[test]
fn a_plan_skips_a_tick_while_another_runs() {
    let (setup, _radarr) = Setup::library();
    let site = setup.sign_in();
    let engine = site.server.engine().unwrap();
    let now = Time::now();
    let inventory = engine.build_inventory(now).unwrap();
    let plan = engine.build_plan(&inventory, now);
    // It can't be over before the tick: a moved item takes at least one look to confirm.
    env::testing::set("COLDARR_SETTLE_CHECK_INTERVAL", "300ms");
    let engine = site.server.engine().unwrap();
    let run = site
        .server
        .start_library_run(engine, &inventory, &plan, false)
        .unwrap();
    for task in [Task::RunPlan, Task::RunTorrentPlan, Task::ExpireSeeds] {
        site.server.run_scheduled(task, now);
        assert!(site.ran(task).is_zero(), "{task:?}");
    }
    assert!(run.active());
    run.wait();
}

/// Nobody is watching when a scheduled task runs, so a failure is notified - and counts as
/// the run, so that a broken setup isn't tried and notified every minute.
#[test]
fn a_check_that_fails_is_reported() {
    for (task, title) in [
        (Task::RescanCold, "Cold storage check failed"),
        (Task::RefreshLinks, "Links cache refresh failed"),
        (Task::ScanCutoffs, "Quality-cutoff scan failed"),
        (Task::ScanOrphans, "Orphaned storage scan failed"),
        (Task::ScanTrackers, "Tracker scan failed"),
    ] {
        for history in [false, true] {
            let (setup, radarr) = Setup::library();
            setup.connect("qbittorrent", &Fake::unreachable());
            let apprise = setup.apprise();
            let site = setup.sign_in();
            let why = if history {
                site.break_history();
                "parsing history"
            } else {
                radarr.fail("/api/v3/movie");
                radarr.fail("/api/v3/wanted/cutoff");
                ""
            };
            let now = Time::now();
            site.server.run_scheduled(task, now);
            let notes = apprise.notes();
            assert_eq!(notes.len(), 1, "{task:?}: {notes:?}");
            notes[0].check("failure", title, &[why]);
            assert_eq!(site.ran(task), now, "{task:?}");
        }
    }
}

#[test]
fn a_check_never_runs_twice_at_once() {
    let (setup, radarr) = Setup::library();
    // The tracker scan is only on the page with qBittorrent connected.
    setup.connect("qbittorrent", &Fake::unreachable());
    let apprise = setup.apprise();
    let site = setup.sign_in();
    let busy = &site.server.busy;
    for (task, lock) in [
        (Task::RescanCold, &busy.rescan),
        (Task::RefreshLinks, &busy.links),
        (Task::ScanCutoffs, &busy.cutoffs),
        (Task::ScanOrphans, &busy.orphans),
        (Task::ScanTrackers, &busy.trackers),
    ] {
        let _running = lock.lock().unwrap();
        site.server.run_scheduled(task, Time::now());
        assert!(site.ran(task).is_zero(), "{task:?}");
        if task.run_now_label().is_some() {
            let target = format!("/settings/scheduler/{}/run", task.key());
            assert_has(&site.submit(&target, &[]), &["is already in progress"]);
        }
    }
    assert!(apprise.notes().is_empty() && radarr.server.requests().is_empty());
}

#[test]
fn a_task_can_be_run_now() {
    let (setup, radarr) = Setup::library();
    let site = setup.sign_in();
    let tasks = [
        (
            Task::RefreshLinks,
            "Links cache refreshed.",
            "fetching radarr link targets",
        ),
        (
            Task::ScanCutoffs,
            "Quality-cutoff scan finished.",
            "fetching radarr cutoff-unmet movie IDs",
        ),
        (
            Task::ScanOrphans,
            "Orphaned storage scan finished.",
            "fetching radarr movies",
        ),
    ];
    let run = |task: Task| site.submit(&format!("/settings/scheduler/{}/run", task.key()), &[]);
    for path in ["/api/v3/movie", "/api/v3/wanted/cutoff"] {
        radarr.fail(path);
    }
    for (task, _, why) in tasks {
        let page = run(task);
        assert_has(&page, &[why]);
        assert_lacks(&page, &["alert-ok"]);
        assert!(site.ran(task).is_zero(), "{task:?}");
    }
    radarr.state().failing.clear();
    for (task, done, _) in tasks {
        assert_has(&run(task), &[done, "Last ran: "]);
        assert!(!site.ran(task).is_zero(), "{task:?}");
    }
    let engine = site.server.engine().unwrap();
    assert!(!engine.cutoffs.get().refreshed_at.is_zero());
}

#[test]
fn a_scheduled_refresh_fills_in_the_links() {
    let (mut setup, _radarr) = Setup::library();
    setup.schedule(Task::RefreshLinks, hourly());
    setup.schedule(Task::ScanCutoffs, hourly());
    let apprise = setup.apprise();
    let site = setup.sign_in();
    let now = Time::now();
    site.server.tick(now);
    assert_eq!(site.ran(Task::RefreshLinks), now);
    let notes = apprise.notes();
    assert_eq!(notes.len(), 2);
    notes[0].check(
        "success",
        "Quality-cutoff scan finished",
        &["0 movie(s), 0 series"],
    );
    notes[1].check("success", "Links cache refreshed", &[]);
    // It's kept in a file, too.
    let saved = linkcache::Store::load(&site.at("coldarr-linkcache.json")).unwrap();
    assert_eq!(saved.get(), site.server.link_cache.get());
    assert!(!saved.get().refreshed_at.is_zero());
}

#[test]
fn a_health_check_covers_each_cold_path() {
    let (mut setup, _radarr) = Setup::library();
    setup.config.notifications.verbose = true;
    setup.tier("sat", TierDomain::Library, TierRole::Cold).paths = vec!["/unplugged".into()];
    let apprise = setup.apprise();
    let site = setup.sign_in();
    site.server.run_scheduled(Task::RescanCold, Time::now());
    let notes = apprise.notes();
    assert_eq!(notes.len(), 3);
    notes[0].check("info", "cold", &["% used"]);
    notes[1].check("failure", "sat unavailable", &["does not exist"]);
    notes[2].check(
        "warning",
        "Cold storage check: 1 issue(s)",
        &["% used; sat", "does not exist"],
    );

    site.configure(|config| config.tiers.truncate(2));
    site.server.run_scheduled(Task::RescanCold, Time::now());
    apprise.notes()[4].check("success", "Cold storage check finished", &["cold"]);
    site.configure(|config| config.tiers.truncate(1));
    site.server.run_scheduled(Task::RescanCold, Time::now());
    let title = "Cold storage check finished";
    apprise.notes()[5].check("info", title, &["No cold tiers configured."]);
}

/// Moving a run that's already been today to later today doesn't make it run again.
#[test]
fn saving_a_schedule_isnt_a_run() {
    let site = Setup::new().sign_in();
    let now = Time::now();
    site.server.record_ran(Task::RunPlan, now);
    let form = [
        ("enabled", "on"),
        ("unit", "daily"),
        ("every", "1"),
        ("at", "23:59"),
    ];
    site.submit("/settings/scheduler/run_plan", &form);
    assert_eq!(
        site.server.timing(Task::RunPlan),
        Timing {
            anchor: now,
            last_ran: now
        }
    );
}

#[test]
fn a_restart_changes_nothing() {
    let (mut setup, radarr) = Setup::library();
    setup.schedule(Task::RunPlan, daily(1, "06:00"));
    let site = setup.sign_in();
    site.server.record_ran(Task::RunPlan, sept(12, 6, 0));
    site.server.record_ran(Task::ScanOrphans, sept(12, 6, 45));

    // Before the day's slot, which it still keeps.
    let site = site.restart(sept(13, 3, 0));
    assert_eq!(site.ran(Task::RunPlan), sept(12, 6, 0));
    assert_eq!(site.ran(Task::ScanOrphans), sept(12, 6, 45));
    let page = text(&site.server.scheduler_page());
    assert_has(
        &page,
        &["Last ran: 2026-09-12 06:00", "Last ran: 2026-09-12 06:45"],
    );
    site.server.tick(sept(13, 3, 1));
    assert!(radarr.moves().is_empty());
    site.server.tick(sept(13, 6, 0));
    site.wait_for_moves();
    assert_eq!(
        (radarr.moves().len(), site.ran(Task::RunPlan)),
        (1, sept(13, 6, 0))
    );
}

#[test]
fn a_restart_keeps_its_place_in_a_longer_cycle() {
    let (mut setup, radarr) = Setup::library();
    setup.schedule(Task::RunPlan, daily(2, "06:00"));
    let site = setup.sign_in();
    site.server.record_ran(Task::RunPlan, sept(12, 6, 0));
    let site = site.restart(sept(13, 14, 0));
    site.server.tick(sept(13, 14, 1));
    assert!(radarr.moves().is_empty());
    site.server.tick(sept(14, 6, 0));
    site.wait_for_moves();
    assert_eq!(radarr.moves().len(), 1);
}

/// Starting Coldarr never starts a task: a slot it slept through is skipped.
#[test]
fn a_missed_slot_isnt_made_up_for() {
    let (mut setup, radarr) = Setup::library();
    setup.schedule(Task::RunPlan, daily(1, "06:00"));
    let site = setup.sign_in();
    site.server.record_ran(Task::RunPlan, sept(12, 6, 0));
    let site = site.restart(sept(13, 14, 0));
    site.server.tick(sept(13, 14, 1));
    assert!(radarr.server.requests().is_empty());
    site.server.tick(sept(14, 6, 0));
    site.wait_for_moves();
    assert_eq!(radarr.moves().len(), 1);
}

/// What ran is still known until Coldarr stops, and isn't undone for want of a file.
#[test]
fn a_run_counts_even_if_it_cant_be_saved() {
    let site = Setup::new().sign_in();
    std::fs::create_dir(site.at("coldarr-scheduler.json.tmp")).unwrap();
    let now = Time::now();
    site.server.run_scheduled(Task::RefreshLinks, now);
    assert_eq!(site.ran(Task::RefreshLinks), now);
    assert!(capture::contains(
        "a restart may change when tasks next run"
    ));
}

/// The real thing, ticking by itself - and still running the rest once a task has gone wrong.
#[test]
fn the_scheduler_ticks() {
    env::testing::set("COLDARR_SCHEDULER_TICK_INTERVAL", "5ms");
    let mut setup = Setup::new();
    setup.schedule(Task::RunPlan, hourly());
    setup.schedule(Task::RefreshLinks, hourly());
    let apprise = setup.apprise();
    let site = setup.start().unwrap();
    let server = site.server.clone();
    let broken = std::thread::spawn(move || {
        let _runs = server.runs.lock();
        panic!("on purpose");
    });
    broken.join().unwrap_err();

    site.server.start_scheduler();
    assert_eq!(site.server.timing(Task::RunPlan).last_ran, Time::ZERO);
    // Starting put both off by an hour, which has now gone by.
    let hour_ago = Time::now().minus(SignedDuration::from_hours(1));
    site.server.record_ran(Task::RunPlan, hour_ago);
    site.server.record_ran(Task::RefreshLinks, hour_ago);
    apprise.wait_for(1)[0].check("success", "Links cache refreshed", &[]);
    assert_eq!(site.ran(Task::RunPlan), hour_ago);
    assert!(capture::contains("scheduler: run-plan ended unexpectedly"));
}

/// One that panicked let go of its lock, whatever state it left that in.
#[test]
fn a_check_that_panicked_can_run_again() {
    let (setup, _radarr) = Setup::library();
    let site = setup.sign_in();
    let server = site.server.clone();
    let broken = std::thread::spawn(move || {
        let _running = server.busy.cutoffs.lock();
        panic!("on purpose");
    });
    broken.join().unwrap_err();
    let now = Time::now();
    site.server.run_scheduled(Task::ScanCutoffs, now);
    assert_eq!(site.ran(Task::ScanCutoffs), now);
}
