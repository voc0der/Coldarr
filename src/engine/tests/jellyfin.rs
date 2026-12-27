use std::sync::Mutex;
use std::time::Instant;

use super::*;
use crate::env::testing;
use crate::model::MediaItem;
use crate::mover::{MoveReporter as _, MoveStatus, RunEntry};
use crate::planner::{MoveEntry, Plan};

/// What a fake Jellyfin has been asked for, and how it answers.
#[derive(Default)]
struct State {
    fail_reports: bool,
    fail_scan: bool,
    /// The library it lists. Until an item is listed at its new path, it never resolves.
    items: Vec<Value>,
    /// What it lists from the first report on.
    items_after_report: Option<Vec<Value>>,
    reported: Vec<String>,
    scans: usize,
    refreshed: Vec<String>,
    dates_set: Vec<(String, String)>,
}

struct FakeJellyfin {
    server: Server,
    state: Arc<Mutex<State>>,
}

impl FakeJellyfin {
    fn new(items: Vec<Value>) -> FakeJellyfin {
        let state = Arc::new(Mutex::new(State {
            items,
            ..State::default()
        }));
        let answering = state.clone();
        let server = Server::new(move |request| answer(&mut answering.lock().unwrap(), request));
        FakeJellyfin { server, state }
    }

    /// An engine that gives up on an unresolved item after `timeout`.
    fn engine(&self, timeout: &str) -> Engine {
        testing::set("COLDARR_JELLYFIN_RESOLVE_TIMEOUT", timeout);
        testing::set("COLDARR_JELLYFIN_RESOLVE_INTERVAL", "5ms");
        let setup = Setup::new();
        setup.connect("jellyfin", &self.server.url);
        setup.engine()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

fn answer(state: &mut State, request: &Request) -> Reply {
    let done = || Reply::status(204, "");
    match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/Library/Media/Updated") => {
            if state.fail_reports {
                return Reply::status(503, "busy");
            }
            let updates = request.json()["Updates"].as_array().unwrap().clone();
            let paths = updates
                .iter()
                .map(|u| u["Path"].as_str().unwrap().to_string());
            state.reported.extend(paths);
            if let Some(items) = state.items_after_report.take() {
                state.items = items;
            }
            done()
        }
        ("POST", "/Library/Refresh") => {
            state.scans += 1;
            if state.fail_scan {
                Reply::status(500, "scan refused")
            } else {
                done()
            }
        }
        ("GET", "/Users") => Reply::ok(r#"[{"Id": "u1"}]"#),
        ("GET", "/Users/u1/Items") => Reply::json(&json!({ "Items": state.items })),
        ("GET", path) => {
            let id = path.rsplit('/').next().unwrap();
            let item = state.items.iter().find(|item| item["Id"] == id);
            item.map_or_else(Reply::not_found, Reply::json)
        }
        (_, path) => {
            let path = path.strip_prefix("/Items/").unwrap();
            match path.strip_suffix("/Refresh") {
                Some(id) => state.refreshed.push(id.into()),
                None => {
                    let date = request.json()["DateCreated"].as_str().unwrap().to_string();
                    state.dates_set.push((path.into(), date));
                }
            }
            done()
        }
    }
}

fn item(id: &str, kind: &str, path: &str) -> Value {
    json!({ "Id": id, "Type": kind, "Path": path, "DateCreated": "2026-09-30T02:15:00.0000000Z" })
}

fn entry(title: &str) -> MoveEntry {
    MoveEntry {
        item: MediaItem {
            title: title.into(),
            path: format!("/hot/{title}"),
            ..MediaItem::default()
        },
        from_tier: "hot".into(),
        from_role: TierRole::Hot,
        from_path: "/hot".into(),
        to_tier: "cold".into(),
        to_path: "/cold".into(),
        phase: 0,
        max_used_percent: 0.0,
        score: 0.0,
        reasons: Vec::new(),
    }
}

fn plan(titles: &[&str]) -> Plan {
    Plan {
        entries: titles.iter().map(|title| entry(title)).collect(),
        ..Plan::default()
    }
}

/// An entry that moved, and landed in the cold tier.
fn moved(title: &str, reported: bool) -> RunEntry<MoveEntry> {
    let mut moved = RunEntry::pending(entry(title), String::new());
    moved.status = MoveStatus::Done;
    moved.landed_path = Some(format!("/cold/{title}"));
    moved.reported = reported;
    moved
}

#[test]
fn does_nothing_without_jellyfin() {
    let engine = Setup::new().engine();
    let (follow_up, result) = engine.start_jellyfin_follow_up(&plan(&["Movie A"]));
    assert!(follow_up.is_none() && result.is_ok());
    assert!(engine.arr_mover(None).reporter.is_none());
    engine
        .notify_jellyfin_moved(&[moved("Movie A", false)], None)
        .unwrap();
}

/// Reporting a path Jellyfin already has queued restarts its library monitor's debounce,
/// pushing back the very rescan that earlier report asked for - so an item the run already
/// reported has to be resolved and refreshed without being reported a second time.
#[test]
fn reports_only_what_the_run_could_not() {
    // A movie reports its video file, a series its folder.
    let jellyfin = FakeJellyfin::new(vec![
        item("reported", "Movie", "/cold/Reported/Reported.mkv"),
        item("unreported", "Series", "/cold/Unreported"),
    ]);
    let moved = [moved("Reported", true), moved("Unreported", false)];
    jellyfin
        .engine("5s")
        .notify_jellyfin_moved(&moved, None)
        .unwrap();
    let mut state = jellyfin.state();
    state.refreshed.sort();
    assert_eq!(state.reported, ["/hot/Unreported", "/cold/Unreported"]);
    assert_eq!(state.refreshed, ["reported", "unreported"]);
    assert_eq!(state.scans, 0);
}

/// The date goes back on the mover's landing signal for that item, not at the end of the run,
/// so a run that stops part way through has only lost the items still waiting on Jellyfin.
/// The end of the run then waits for that follow-up and does not repeat it.
#[test]
fn puts_back_the_date_as_the_move_lands() {
    let mut old = item("old", "Movie", "/hot/Movie A/Movie A.mkv");
    old["DateCreated"] = json!("2021-03-14T12:00:00.0000000Z");
    let jellyfin = FakeJellyfin::new(vec![old]);
    jellyfin.state().items_after_report =
        Some(vec![item("new", "Movie", "/cold/Movie A/Movie A.mkv")]);
    let engine = jellyfin.engine("5s");
    let (follow_up, result) = engine.start_jellyfin_follow_up(&plan(&["Movie A"]));
    result.unwrap();
    let follow_up = follow_up.unwrap();

    // The mover's landing signal, with the rest of the run still to go.
    let reporter = engine.arr_mover(Some(&follow_up)).reporter.unwrap();
    reporter
        .report_moved("/hot/Movie A", "/cold/Movie A")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while jellyfin.state().refreshed.is_empty() {
        assert!(
            Instant::now() < deadline,
            "never followed up before the end of the run"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let (id, date) = jellyfin.state().dates_set[0].clone();
    assert_eq!(id, "new");
    assert!(date.starts_with("2021-03-14T12:00:00"), "{date}");

    engine
        .notify_jellyfin_moved(&[moved("Movie A", true)], Some(&follow_up))
        .unwrap();
    assert_eq!(jellyfin.state().refreshed, ["new"], "not repeated");
}

/// A move with no recorded landing path can't be targeted by path, so the only help left is
/// the whole-library scan - and the error still says which item that was.
#[test]
fn falls_back_to_a_library_scan() {
    let jellyfin = FakeJellyfin::new(Vec::new());
    let engine = jellyfin.engine("5s");
    let mut lost = [moved("Lost Movie", false)];
    lost[0].landed_path = None;
    let err = error(engine.notify_jellyfin_moved(&lost, None));
    let want = "no landed path recorded for Lost Movie; fell back to a whole-library scan";
    assert_eq!(err, want);
    assert_eq!(jellyfin.state().scans, 1);

    jellyfin.state().fail_scan = true;
    let err = error(engine.notify_jellyfin_moved(&lost, None));
    assert!(
        err.contains("; whole-library fallback scan also failed: "),
        "{err}"
    );
}

/// An item whose mid-run follow-up never resolved is reported as a failure at the end of the
/// run (with the library-scan fallback), but is neither reported to Jellyfin nor resolved a
/// second time.
#[test]
fn a_failed_follow_up_is_surfaced_not_repeated() {
    let jellyfin = FakeJellyfin::new(Vec::new());
    let engine = jellyfin.engine("50ms");
    let (follow_up, _) = engine.start_jellyfin_follow_up(&Plan::default());
    let follow_up = follow_up.unwrap();
    follow_up
        .report_moved("/hot/Movie A", "/cold/Movie A")
        .unwrap();
    let moved = [moved("Movie A", true)];
    let err = error(engine.notify_jellyfin_moved(&moved, Some(&follow_up)));
    assert!(
        err.contains("no Jellyfin item appeared at /cold/Movie A"),
        "{err}"
    );
    assert!(err.ends_with("fell back to a whole-library scan"), "{err}");
    assert_eq!(jellyfin.state().reported, ["/hot/Movie A", "/cold/Movie A"]);
}

/// A report that fails as the move lands comes back as an error (so the mover marks the item
/// unreported) and starts no follow-up - leaving the end of the run to report and refresh
/// it.
#[test]
fn a_failed_report_is_left_for_the_end_of_the_run() {
    let jellyfin = FakeJellyfin::new(vec![item("a", "Movie", "/cold/Movie A/Movie A.mkv")]);
    jellyfin.state().fail_reports = true;
    let engine = jellyfin.engine("5s");
    let (follow_up, _) = engine.start_jellyfin_follow_up(&Plan::default());
    let follow_up = follow_up.unwrap();
    assert!(
        follow_up
            .report_moved("/hot/Movie A", "/cold/Movie A")
            .is_err()
    );

    jellyfin.state().fail_reports = false;
    let moved = [moved("Movie A", false)];
    engine
        .notify_jellyfin_moved(&moved, Some(&follow_up))
        .unwrap();
    let state = jellyfin.state();
    assert_eq!(state.reported, ["/hot/Movie A", "/cold/Movie A"]);
    assert_eq!((state.refreshed.len(), state.scans), (1, 0));
}

/// Dates that can't be read don't hold the run back.
#[test]
fn unreadable_dates_are_reported_with_a_usable_follow_up() {
    let failing = Server::fixed(500, "boom");
    let setup = Setup::new();
    setup.connect("jellyfin", &failing.url);
    let (follow_up, result) = setup.engine().start_jellyfin_follow_up(&plan(&["Movie A"]));
    assert!(follow_up.is_some() && result.is_err());
}
