use std::sync::Mutex;

use jiff::SignedDuration;
use serde_json::json;

use super::fakes::unfinished;
use super::*;
use crate::diskusage;
use crate::logging::capture;
use crate::mover::{Lock, RunProgress, RunSnapshot};
use crate::planner::MoveEntry;
use crate::testserver::{Reply, Server as Fake};
use crate::time::Time;
use crate::webui::runs::{ApplyRun, ApplyStatus};

impl Site {
    /// Starts the current plan's moves, and waits for the run to be over.
    fn apply(&self, restore_user_data: bool) {
        let engine = self.server.engine().unwrap();
        let inventory = engine.build_inventory(Time::now()).unwrap();
        let plan = engine.build_plan(&inventory, Time::now());
        assert_eq!(plan.entries.len(), 1);
        let run = self
            .server
            .start_library_run(engine, &inventory, &plan, restore_user_data);
        run.unwrap().wait();
    }
}

/// What a page offering a plan has, and one refusing to mustn't.
const OFFER: [&str; 3] = [
    "action=\"/plan/apply\"",
    "item(s)",
    "nothing moves until you click Apply",
];

#[test]
fn a_plan_is_shown_before_anything_moves() {
    let (setup, radarr) = Setup::library();
    let site = setup.sign_in();
    let page = site.page("/plan");
    assert_has(&page, &OFFER);
    assert_has(
        &page,
        &[
            "Movie A",
            "1 item(s), 0.0 GB total",
            "Proceed with 1 move(s)?",
        ],
    );
    assert_has(
        &page,
        &[
            &format!("hot ({})", site.at("hot")),
            &format!("cold ({})", site.at("cold")),
        ],
    );
    assert_has(
        &page,
        &[
            &format!("{}/movie/slug-1", radarr.server.url),
            "Open in radarr",
        ],
    );
    // Nothing visible changes for 5 MB.
    assert_lacks(&page, &["Projected usage"]);
    assert!(radarr.moves().is_empty());
}

/// The space that downloads still in progress will take from a library disk counts too.
#[test]
fn a_plan_projects_usage() {
    let (setup, _radarr) = Setup::library();
    let qbit = Qbit::new();
    let hot = setup.at("hot");
    let total = diskusage::stat(&hot).unwrap().total_bytes;
    qbit.add(unfinished("a1", "Fetching", "manual", &hot, total / 100));
    setup.connect("qbittorrent", &qbit.server.url);
    let page = setup.sign_in().page("/plan");
    let (_, usage) = page.split_once("Projected usage").unwrap();
    assert_has(usage, &[&hot]);
}

const UNAVAILABLE: &str = "storage unavailable, refusing to move anything";

#[test]
fn a_refused_plan_is_only_the_refusal() {
    type Break = fn(&Site, &Radarr);
    let cases: [(&str, &str, Break); 5] = [
        (UNAVAILABLE, "", |site, _| {
            std::fs::remove_dir_all(site.at("cold")).unwrap();
        }),
        (
            "Radarr is still executing 1 move command(s)",
            "refusing to apply: ",
            |_, radarr| {
                radarr.state().moving = 1;
            },
        ),
        ("parsing history", "", |site, _| {
            std::fs::write(site.at("history.json"), "{").unwrap()
        }),
        ("checking radarr for in-flight moves", "", |_, radarr| {
            radarr.fail("/api/v3/command")
        }),
        ("fetching movies from radarr", "", |_, radarr| {
            radarr.fail("/api/v3/movie")
        }),
    ];
    for (want, applying, break_it) in cases {
        let (setup, radarr) = Setup::library();
        let site = setup.sign_in();
        break_it(&site, &radarr);
        let page = site.page("/plan");
        assert_has(&page, &[want]);
        assert_lacks(&page, &OFFER);
        let response = site.post("/plan/apply", &[]);
        if response.status == StatusCode::OK {
            assert_has(&text(&response), &[&format!("{applying}{want}")]);
            assert_lacks(&text(&response), &OFFER);
        } else {
            // With nowhere to move to there's nothing to apply, and the page says why.
            assert_eq!((location(&response), want), ("/plan", UNAVAILABLE));
        }
        assert!(radarr.moves().is_empty(), "{want}");
    }
}

#[test]
fn applying_runs_in_the_background() {
    let (setup, radarr) = Setup::library();
    let site = setup.sign_in();
    // The polled part is empty while there's never been an apply.
    let response = site.get("/plan/apply/status/partial");
    assert_eq!(
        (text(&response).trim(), &response.headers["hx-refresh"]),
        ("", &HeaderValue::from_static("true"))
    );

    let response = site.post("/plan/apply", &[]);
    assert_eq!(
        (response.status, location(&response)),
        (StatusCode::SEE_OTHER, "/plan")
    );
    site.wait_for_moves();
    let moves = radarr.moves();
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0]["rootFolderPath"], site.at("cold"));

    let page = site.page("/plan");
    assert_has(
        &page,
        &[
            "Last apply result",
            "Moves finished",
            "1 of 1 moves processed",
        ],
    );
    assert_has(
        &page,
        &[
            "aria-valuenow=\"100\"",
            "1 moved, 0 failed",
            "Nothing to move",
        ],
    );
    assert_lacks(&page, &["hx-trigger"]);
    let response = site.get("/plan/apply/status/partial");
    assert_eq!(response.headers["hx-refresh"], "true");
    assert_has(&text(&response), &["1 moved, 0 failed"]);

    // With nothing left to move, applying again does nothing.
    let response = site.post("/plan/apply", &[]);
    assert_eq!(
        (response.status, location(&response)),
        (StatusCode::SEE_OTHER, "/plan")
    );
    assert_eq!(radarr.moves().len(), 1);
}

#[test]
fn a_failed_move_says_why() {
    let (setup, radarr) = Setup::library();
    radarr.fail("/api/v3/movie/editor");
    let site = setup.sign_in();
    site.apply(false);
    let status = text(&site.get("/plan/apply/status/partial"));
    assert_has(
        &status,
        &[
            "0 moved, 1 failed",
            "Finished with errors",
            "apply-progress-errors",
        ],
    );
    assert_has(&status, &["failed: ", "500"]);
}

/// Moves that have just finished: none at all.
fn over() -> Arc<RunProgress<MoveEntry>> {
    let now = Time::now();
    RunProgress::at(RunSnapshot {
        started: now,
        finished: now,
        done: true,
        entries: Vec::new(),
    })
}

/// Jellyfin can take minutes to notice what moved. The run isn't over until it has, and
/// nothing else may start: it would only get as far as the mover lock.
#[test]
fn a_run_lasts_until_jellyfin_is_done() {
    let (setup, radarr) = Setup::library();
    let site = setup.sign_in();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let progress = over();
    let lock = Lock::acquire(site.dir.path().to_str().unwrap()).unwrap();
    let run = ApplyRun::follow(progress, lock, String::new(), move |_, _| {
        let _ = wait.recv();
    });
    site.server.runs.lock().unwrap().library = Some(run.clone());

    assert!(site.server.applying());
    let page = site.page("/plan");
    assert_has(
        &page,
        &[
            "Applying",
            "Final library update",
            "Updating Jellyfin…",
            "every 2s",
        ],
    );
    assert_lacks(&page, &OFFER);
    assert_lacks(
        &page,
        &["Estimated time remaining", "apply-progress-complete"],
    );
    let response = site.get("/plan/apply/status/partial");
    assert!(!response.headers.contains_key("hx-refresh"));
    assert_eq!(location(&site.post("/plan/apply", &[])), "/plan");
    assert!(radarr.moves().is_empty());

    drop(release);
    run.wait();
    assert!(!site.server.applying());
    assert!(Lock::acquire(site.dir.path().to_str().unwrap()).is_ok());

    // It's old news an hour later.
    let later = |minutes| Time::now().plus(SignedDuration::from_mins(minutes));
    assert!(ApplyStatus::library(&run, later(59)).is_some());
    assert!(ApplyStatus::library(&run, later(61)).is_none());
}

#[test]
fn a_run_ends_even_if_what_follows_it_panics() {
    let site = Setup::new().sign_in();
    let folder = site.dir.path().to_str().unwrap();
    let progress = over();
    let lock = Lock::acquire(folder).unwrap();
    let run = ApplyRun::follow(progress, lock, String::new(), |_, _| panic!("on purpose"));
    run.wait();
    assert!(!run.active());
    assert!(Lock::acquire(folder).is_ok());
}

/// A Jellyfin that has found Movie A at its new path. Its scheduled tasks answer `tasks`,
/// and its library `library`.
struct Jellyfin {
    server: Fake,
    events: Arc<Mutex<Vec<&'static str>>>,
}

impl Jellyfin {
    fn new(cold: &str, readable: bool, tasks: Reply) -> Jellyfin {
        let events: Arc<Mutex<Vec<&str>>> = Arc::default();
        let log = events.clone();
        let item = json!({ "Items": [{
            "Id": "moved", "Type": "Movie", "Path": format!("{cold}/Movie A/Movie A.mkv"),
        }] });
        let server = Fake::new(move |request| {
            let (event, reply) = match request.path.as_str() {
                "/Users" => ("", Reply::ok(r#"[{"Id": "u1"}]"#)),
                "/Users/u1/Items" if request.query("Filters") == "IsFavorite" => {
                    ("", Reply::ok(r#"{"Items": []}"#))
                }
                "/Users/u1/Items" if !readable => ("", Reply::status(503, "library busy")),
                "/Users/u1/Items" => ("", Reply::json(&item)),
                "/Library/Media/Updated" => ("", Reply::status(204, "")),
                "/Library/Refresh" => ("full scan", Reply::status(204, "")),
                "/Items/moved/Refresh" => ("confirmed", Reply::status(204, "")),
                "/ScheduledTasks" => ("task looked up", tasks.clone()),
                "/ScheduledTasks/Running/restore" => ("task started", Reply::status(204, "")),
                _ => ("", Reply::not_found()),
            };
            if !event.is_empty() {
                log.lock().unwrap().push(event);
            }
            reply
        });
        Jellyfin { server, events }
    }
}

const TASKS: &str = r#"[{"Id": "restore", "Key": "UserDataRestore", "State": "Idle"}]"#;

/// The restore follows the whole plan, once, when the last item moved is known to Jellyfin
/// at its new path.
#[test]
fn user_data_is_restored_at_the_very_end() {
    let (setup, _radarr) = Setup::library();
    let jellyfin = Jellyfin::new(&setup.at("cold"), true, Reply::ok(TASKS));
    setup.connect("jellyfin", &jellyfin.server.url);
    let site = setup.sign_in();
    site.apply(true);
    assert_eq!(
        *jellyfin.events.lock().unwrap(),
        ["confirmed", "task looked up", "task started"]
    );
}

/// Jellyfin only follows the moves. Trouble there never stops them, but the restore waits
/// on every moved item having been found.
#[test]
fn jellyfin_trouble_never_blocks_the_moves() {
    env::testing::set("COLDARR_JELLYFIN_RESOLVE_TIMEOUT", "50ms");
    env::testing::set("COLDARR_JELLYFIN_RESOLVE_INTERVAL", "5ms");
    let (setup, radarr) = Setup::library();
    let jellyfin = Jellyfin::new(&setup.at("cold"), false, Reply::ok(TASKS));
    setup.connect("jellyfin", &jellyfin.server.url);
    let site = setup.sign_in();
    site.apply(true);
    assert_eq!(radarr.moves().len(), 1);
    assert_eq!(*jellyfin.events.lock().unwrap(), ["full scan"]);
    assert!(capture::contains(
        "reading Jellyfin's date added for the planned items failed"
    ));
    assert!(capture::contains(
        "webui: jellyfin update after apply failed: "
    ));
}

#[test]
fn a_restore_that_cant_start_doesnt_hold_up_the_run() {
    let (setup, radarr) = Setup::library();
    let site = setup.sign_in();
    site.apply(true);
    assert_eq!(radarr.moves().len(), 1);
    assert!(capture::contains(
        "Jellyfin connection is not configured or enabled"
    ));

    let (setup, radarr) = Setup::library();
    let crashed = Reply::status(500, "plugin crashed");
    let jellyfin = Jellyfin::new(&setup.at("cold"), true, crashed);
    setup.connect("jellyfin", &jellyfin.server.url);
    let site = setup.sign_in();
    site.apply(true);
    assert_eq!(radarr.moves().len(), 1);
    assert_eq!(
        *jellyfin.events.lock().unwrap(),
        ["confirmed", "task looked up"]
    );
    assert!(capture::contains(
        "starting Jellyfin user-data restore after apply failed"
    ));
    assert!(Lock::acquire(site.dir.path().to_str().unwrap()).is_ok());
}
