use serde_json::{Value, json};

use super::*;
use crate::config::SeedingConfig;
use crate::downloader::{Downloader, StatusError};
use crate::history::{DownloadAction, DownloadEvent, DownloadLog};
use crate::mover::{Executor as _, Landing, RequestError};
use crate::qbit::{Auth, Client};
use crate::testclients::{self, Transmission};
use crate::testserver::{Reply, Request, Server};
use crate::transmission;

/// What a fake qBittorrent holds.
#[derive(Default)]
struct Held {
    torrents: HashMap<String, Value>,
    categories: Vec<String>,
    writes: Vec<String>,
    /// A path that fails, and with what.
    failing: Option<(&'static str, u16)>,
    /// Answers deletes 200 without deleting, as qBittorrent does whatever happens.
    ignore_deletes: bool,
    /// Stops answering once something has been deleted.
    die_after_delete: bool,
}

struct FakeQbit {
    server: Server,
    held: Arc<Mutex<Held>>,
}

impl FakeQbit {
    fn new(torrents: Vec<Value>) -> FakeQbit {
        let torrents = torrents
            .into_iter()
            .map(|t| (t["hash"].as_str().unwrap().to_string(), t));
        let held = Arc::new(Mutex::new(Held {
            torrents: torrents.collect(),
            ..Held::default()
        }));
        let answering = held.clone();
        FakeQbit {
            server: Server::new(move |request| answer(&mut answering.lock().unwrap(), request)),
            held,
        }
    }

    fn client(&self) -> Arc<Client> {
        Arc::new(Client::new(&self.server.url, Auth::default()))
    }

    fn set(&self, hash: &str, changes: Value) {
        let mut held = self.held.lock().unwrap();
        let torrent = held
            .torrents
            .get_mut(hash)
            .unwrap()
            .as_object_mut()
            .unwrap();
        torrent.extend(changes.as_object().unwrap().clone());
    }

    fn fail(&self, path: &'static str, status: u16) {
        self.held.lock().unwrap().failing = Some((path, status));
    }

    /// Every write since last asked.
    fn writes(&self) -> Vec<String> {
        std::mem::take(&mut self.held.lock().unwrap().writes)
    }
}

fn answer(held: &mut Held, request: &Request) -> Reply {
    let path = request
        .path
        .strip_prefix("/api/v2/torrents/")
        .unwrap_or_default();
    if held.die_after_delete && held.torrents.is_empty() {
        return Reply::status(503, "restarting");
    }
    if request.method == "POST" {
        held.writes.push(format!("{path}?{}", request.text()));
        if let Some((failing, status)) = held.failing
            && failing == path
        {
            return Reply::status(status, "nope");
        }
    }
    match path {
        "info" => {
            let hashes = request.query("hashes");
            let found: Vec<&Value> = hashes
                .split('|')
                .filter_map(|h| held.torrents.get(h))
                .collect();
            Reply::json(&json!(found))
        }
        "categories" => {
            let categories = held
                .categories
                .iter()
                .map(|c| (c.clone(), json!({ "name": c })));
            Reply::json(&Value::Object(categories.collect()))
        }
        "createCategory" => {
            held.categories.push(request.form("category"));
            Reply::ok("")
        }
        "delete" => {
            if !held.ignore_deletes {
                let hashes = request.form("hashes");
                held.torrents
                    .retain(|hash, _| !hashes.split('|').any(|h| h == hash));
            }
            Reply::ok("")
        }
        _ => Reply::ok(""),
    }
}

/// One member of the test album's cross-seed pair.
fn album(hash: &str, save_path: &str) -> Value {
    json!({
        "hash": hash, "name": "Album", "state": "stalledUP", "save_path": save_path,
        "progress": 1.0, "amount_left": 0, "auto_tmm": false,
    })
}

fn pair_at(save_path: &str) -> FakeQbit {
    FakeQbit::new(vec![album("a", save_path), album("b", save_path)])
}

fn entry() -> MoveEntry {
    MoveEntry {
        name: "Album".into(),
        names: vec!["Album".into(), "Album".into()],
        hashes: vec!["a".into(), "b".into()],
        size_bytes: 1000,
        from_path: "/downloads".into(),
        content_path: "/downloads/Album".into(),
        location: "/seed/music".into(),
        new_content_path: "/seed/music/Album".into(),
        to_path: "/seed".into(),
        ..MoveEntry::default()
    }
}

struct Log {
    dir: tempfile::TempDir,
    log: Arc<DownloadLog>,
}

impl Log {
    fn new() -> Log {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("downloads.json");
        let log = DownloadLog::load(path.to_str().unwrap()).unwrap();
        Log {
            dir,
            log: Arc::new(log),
        }
    }

    /// One whose every save fails.
    fn unwritable() -> Log {
        let log = Log::new();
        std::fs::create_dir(log.dir.path().join("downloads.json.tmp")).unwrap();
        log
    }

    fn last(&self) -> Option<DownloadEvent> {
        self.log.recent(1).into_iter().next()
    }
}

fn mover(qbit: Arc<dyn Downloader>, files: FakeFiles, log: &Log) -> TorrentMover {
    TorrentMover::new(qbit, "seed", Arc::new(files), log.log.clone())
}

fn rejected(result: Result<(), RequestError>) -> anyhow::Error {
    match result {
        Err(RequestError::Rejected(err)) => err,
        other => panic!("{other:?}, want a rejection"),
    }
}

#[test]
fn moves_the_pair_in_one_request() {
    let (qbit, log) = (pair_at("/downloads"), Log::new());
    qbit.set("b", json!({ "auto_tmm": true }));
    let mover = mover(qbit.client(), FakeFiles::default(), &log);
    let e = MoveEntry {
        disable_auto_tmm: vec!["b".into()],
        ..entry()
    };
    mover.request(&e).unwrap();
    let want = [
        "setAutoManagement?hashes=b&enable=false",
        "setLocation?hashes=a%7Cb&location=%2Fseed%2Fmusic",
    ];
    assert_eq!(qbit.writes(), want);
}

/// Each change since the plan skips the move, asking nothing of qBittorrent - so the
/// rest of the run can carry on.
#[test]
fn a_change_since_the_plan_skips_the_move() {
    #[track_caller]
    fn check(changes: Value, want: &str) {
        let (qbit, log) = (pair_at("/downloads"), Log::new());
        qbit.set("a", changes);
        let mover = mover(qbit.client(), FakeFiles::default(), &log);
        let err = format!("{:#}", rejected(mover.request(&entry())));
        assert!(err.contains(want), "{err}");
        assert!(qbit.writes().is_empty());
    }
    check(
        json!({ "state": "downloading", "progress": 0.9, "amount_left": 10 }),
        "Album isn't finished right now (qBittorrent reports downloading) - it moves on a later run, once it's done",
    );
    check(json!({ "state": "checkingUP" }), "isn't finished right now");
    let elsewhere = "has moved since the plan was made - it's now at /elsewhere";
    check(json!({ "save_path": "/elsewhere" }), elsewhere);
    let switched_on = "Automatic Torrent Management was switched on for Album";
    check(json!({ "auto_tmm": true }), switched_on);

    let (gone, log) = (FakeQbit::new(vec![album("a", "/downloads")]), Log::new());
    let mover = mover(gone.client(), FakeFiles::default(), &log);
    let err = rejected(mover.request(&entry()));
    assert_eq!(err.to_string(), "Album is no longer in qBittorrent");
}

/// With Automatic Torrent Management still on, qBittorrent would put the files
/// straight back. If it can't be switched off the move isn't asked for, and the
/// reason is kept.
#[test]
fn refusals_before_or_by_the_request_mean_nothing_moved() {
    let (qbit, log) = (pair_at("/downloads"), Log::new());
    let mover = mover(qbit.client(), FakeFiles::default(), &log);
    qbit.fail("setAutoManagement", 500);
    let e = MoveEntry {
        disable_auto_tmm: vec!["a".into()],
        ..entry()
    };
    let err = rejected(mover.request(&e));
    assert_eq!(
        err.to_string(),
        "switching off Automatic Torrent Management for Album"
    );
    let status = err.downcast_ref::<StatusError>().unwrap();
    assert_eq!(
        status.code, 500,
        "qBittorrent's own answer is still inside it"
    );
    assert_eq!(qbit.writes(), ["setAutoManagement?hashes=a&enable=false"]);

    qbit.fail("setLocation", 409);
    rejected(mover.request(&entry()));
}

#[test]
fn an_answer_lost_to_the_network_is_never_a_refusal() {
    let log = Log::new();
    // Unreachable before the move: nothing was asked, so it's a skip.
    let unreachable = Arc::new(Client::new(&Server::unreachable(), Auth::default()));
    let err = rejected(mover(unreachable, FakeFiles::default(), &log).request(&entry()));
    assert_eq!(
        err.to_string(),
        "checking Album with qBittorrent before moving it"
    );

    let qbit = pair_at("/downloads");
    let held = qbit.held.clone();
    let hangs_up = Server::new(move |request| {
        let mut reply = answer(&mut held.lock().unwrap(), request);
        if request.path.ends_with("setLocation") {
            reply.cut_short = 10;
        }
        reply
    });
    let client = Arc::new(Client::new(&hangs_up.url, Auth::default()));
    let result = mover(client, FakeFiles::default(), &log).request(&entry());
    assert!(
        matches!(result, Err(RequestError::Unknown(_))),
        "{result:?}"
    );
}

#[track_caller]
fn not_yet(mover: &TorrentMover, want: &str) {
    match mover.confirm_landed(&entry()) {
        Landing::Unconfirmed(err) => assert!(format!("{err:#}").contains(want), "{err:#}"),
        other => panic!("{other:?}, want not yet: {want}"),
    }
}

#[track_caller]
fn failed(mover: &TorrentMover, want: &str) {
    match mover.confirm_landed(&entry()) {
        Landing::Failed(err) => assert!(format!("{err:#}").contains(want), "{err:#}"),
        other => panic!("{other:?}, want a final failure: {want}"),
    }
}

#[test]
fn follows_a_move_until_it_lands() {
    let log = Log::new();
    let there = || FakeFiles::with(&[("/seed/music/Album", 1000)]);
    let qbit = pair_at("/downloads");
    let first = mover(qbit.client(), there(), &log);
    not_yet(&first, "still has Album at /downloads"); // queued: nothing has happened yet
    qbit.set("a", json!({ "state": "moving" }));
    not_yet(&first, "still moving");
    qbit.set("a", json!({ "state": "checkingUP" }));
    not_yet(&first, "checking");
    qbit.set("a", json!({ "state": "stalledUP" }));
    // Seen moving, now back.
    failed(&first, "stopped moving Album and left it at /downloads");

    for hash in ["a", "b"] {
        qbit.set(hash, json!({ "save_path": "/seed/music/" }));
    }
    match mover(qbit.client(), there(), &log).confirm_landed(&entry()) {
        Landing::Landed(path) => assert_eq!(path, "/seed/music/Album"),
        other => panic!("{other:?}"),
    }
    let short = mover(
        qbit.client(),
        FakeFiles::with(&[("/seed/music/Album", 500)]),
        &log,
    );
    not_yet(
        &short,
        "500 bytes at /seed/music/Album so far, expected about 1000",
    );
}

/// Transmission answers nothing while it moves something, so once it does answer, a download
/// that's still where it was isn't going anywhere.
#[test]
fn a_client_that_never_shows_a_move_is_believed_once_it_answers() {
    let dir = tempfile::tempdir().unwrap();
    let ssd = dir.path().to_str().unwrap();
    let transmission = Transmission::new();
    transmission.add("a", "Album", &[], ssd);
    let url = &transmission.server.url;
    let client = Arc::new(transmission::Client::new(url, "", testclients::password()));
    let log = Log::new();
    let mover = mover(client, FakeFiles::default(), &log);
    let entry = MoveEntry {
        hashes: vec!["a".into()],
        from_path: ssd.into(),
        ..entry()
    };
    // The first answer may be from before it got around to the move.
    assert!(matches!(
        mover.confirm_landed(&entry),
        Landing::Unconfirmed(_)
    ));
    match mover.confirm_landed(&entry) {
        Landing::Failed(err) => {
            let want =
                format!("move failed: Transmission stopped moving Album and left it at {ssd}");
            assert_eq!(err.to_string(), want);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn what_qbittorrent_reports_as_wrong_is_final() {
    let (qbit, log) = (pair_at("/seed/music"), Log::new());
    let mover = mover(qbit.client(), FakeFiles::default(), &log);
    // qBittorrent says done, Coldarr never sees it: the mount is wrong.
    not_yet(&mover, "can't see /seed/music/Album yet");
    not_yet(&mover, "can't see");
    failed(&mover, "is /seed mounted into Coldarr from the same drive");

    qbit.set("b", json!({ "progress": 0.5, "amount_left": 500 }));
    failed(&mover, "50% complete after the move");
    qbit.set("b", json!({ "state": "missingFiles" }));
    failed(&mover, "missingFiles");
    qbit.held.lock().unwrap().torrents.remove("b");
    failed(&mover, "no longer has Album");
}

/// A landing Coldarr can't look at isn't confirmed, but isn't a failure either - the
/// drive may answer on the next look.
#[test]
fn an_unreadable_destination_may_answer_later() {
    let (qbit, log) = (pair_at("/seed/music"), Log::new());
    let unreadable = |exists: bool, size: bool| {
        let err = |on: bool| on.then(|| "input/output error".to_string());
        FakeFiles {
            exists_error: err(exists),
            size_error: err(size),
            ..FakeFiles::with(&[("/seed/music/Album", 1000)])
        }
    };
    let no_look = mover(qbit.client(), unreadable(true, false), &log);
    not_yet(&no_look, "checking /seed/music/Album: input/output error");
    let no_size = mover(qbit.client(), unreadable(false, true), &log);
    not_yet(&no_size, "sizing /seed/music/Album: input/output error");

    let unreachable = Arc::new(Client::new(&Server::unreachable(), Auth::default()));
    not_yet(
        &mover(unreachable, unreadable(false, false), &log),
        "asking qBittorrent about Album",
    );
}

#[test]
fn labels_and_records_only_after_landing() {
    let (qbit, log) = (pair_at("/seed/music"), Log::new());
    let mover = mover(qbit.client(), FakeFiles::default(), &log);

    let before = Time::now();
    let (reported, result) = mover.landed(&entry(), "/seed/music/Album");
    result.unwrap();
    assert!(!reported, "library apps have nothing to hear about it");
    // The category is created with no save path of its own.
    let want = [
        "createCategory?category=seed&savePath=",
        "setCategory?hashes=a%7Cb&category=seed",
    ];
    assert_eq!(qbit.writes(), want);
    let event = log.last().unwrap();
    assert_eq!(event.action, DownloadAction::Moved);
    assert_eq!(event.to_path, "/seed/music/Album");
    assert_eq!(event.hashes, ["a", "b"]);
    assert!(event.at >= before);

    // The category exists now: only the relabel is sent.
    let relabel = Relabel {
        name: "Album".into(),
        hash: "a".into(),
        category: "music".into(),
        disable_auto_tmm: true,
        ..Relabel::default()
    };
    mover.relabel(&relabel).unwrap();
    let want = [
        "setAutoManagement?hashes=a&enable=false",
        "setCategory?hashes=a&category=seed",
    ];
    assert_eq!(qbit.writes(), want);
    let event = log.last().unwrap();
    assert_eq!(event.action, DownloadAction::Relabeled);
    assert_eq!(event.detail, r#""music" to "seed""#);
}

#[test]
fn a_failed_label_or_record_says_the_move_landed() {
    let (qbit, log) = (pair_at("/seed/music"), Log::unwritable());
    let mover = mover(qbit.client(), FakeFiles::default(), &log);
    let landed = || {
        format!(
            "{:#}",
            mover.landed(&entry(), "/seed/music/Album").1.unwrap_err()
        )
    };
    assert!(
        landed().starts_with("moved, but recording it failed: "),
        "{}",
        landed()
    );

    qbit.fail("setCategory", 409);
    let err = landed();
    assert!(err.contains(r#"giving it the "seed" label failed - the next run tries again"#));
    assert!(
        err.contains("moved, but recording it failed"),
        "both are reported: {err}"
    );
}

#[test]
fn a_failed_relabel_is_reported() {
    let (qbit, log) = (pair_at("/seed/music"), Log::new());
    let relabel = |mover: &TorrentMover, disable_auto_tmm| {
        let relabel = Relabel {
            name: "Album".into(),
            hash: "a".into(),
            disable_auto_tmm,
            ..Relabel::default()
        };
        format!("{:#}", mover.relabel(&relabel).unwrap_err())
    };
    let first = mover(qbit.client(), FakeFiles::default(), &log);
    for (path, disable_auto_tmm, want) in [
        (
            "setAutoManagement",
            true,
            "switching off Automatic Torrent Management for Album",
        ),
        ("createCategory", false, r#"creating the "seed" category"#),
        ("setCategory", false, r#"giving Album the "seed" label"#),
    ] {
        qbit.fail(path, 409);
        let err = relabel(&first, disable_auto_tmm);
        assert!(err.contains(want), "{err}");
    }
    let unreachable = Arc::new(Client::new(&Server::unreachable(), Auth::default()));
    let err = relabel(&mover(unreachable, FakeFiles::default(), &log), false);
    assert!(err.contains("reading qBittorrent's categories"), "{err}");
}

mod removing {
    use super::*;

    fn finished(hash: &str) -> Value {
        json!({
            "hash": hash, "name": "Done", "state": "stalledUP", "save_path": "/seed",
            "content_path": "/seed/Done", "progress": 1.0, "amount_left": 0,
            "seeding_time": 30 * 24 * 3600,
            "completion_on": now().minus(days(30)).timestamp().as_second(),
        })
    }

    fn two_finished() -> FakeQbit {
        FakeQbit::new(vec![finished("a"), finished("b")])
    }

    fn removal() -> Removal {
        Removal {
            name: "Done".into(),
            names: vec!["Done".into(), "Done".into()],
            hashes: vec!["a".into(), "b".into()],
            content_path: "/seed/Done".into(),
            size_bytes: 500,
            seeded: days(30),
            rule: "default: 1 days".into(),
            ..Removal::default()
        }
    }

    fn remove(client: Arc<Client>, log: &Log, removal: &Removal) -> Result<(), String> {
        let remover = Remover {
            client,
            trackers: Arc::new(tracker_hosts(&[
                ("a", &["other.net"]),
                ("b", &["other.net"]),
            ])),
            seeding: SeedingConfig {
                min_seed_days: 1,
                ..SeedingConfig::default()
            },
            log: log.log.clone(),
        };
        remover
            .remove(removal, now())
            .map_err(|err| format!("{err:#}"))
    }

    #[test]
    fn deletes_the_files_unless_something_needs_them() {
        let (qbit, log) = (two_finished(), Log::new());
        remove(qbit.client(), &log, &removal()).unwrap();
        assert_eq!(qbit.writes(), ["delete?hashes=a%7Cb&deleteFiles=true"]);
        let event = log.last().unwrap();
        assert_eq!(
            (event.action, event.size_bytes),
            (DownloadAction::Removed, 500)
        );
        assert_eq!(event.detail, "seeded 30 days (default: 1 days)");
        assert_eq!(event.at, now());

        // Files kept: the download leaves qBittorrent, its files stay.
        let (qbit, log) = (two_finished(), Log::new());
        let kept = Removal {
            kept_for: Some("Other".into()),
            ..removal()
        };
        remove(qbit.client(), &log, &kept).unwrap();
        assert_eq!(qbit.writes(), ["delete?hashes=a%7Cb&deleteFiles=false"]);
        let event = log.last().unwrap();
        assert_eq!(
            (event.action, event.size_bytes),
            (DownloadAction::Unlisted, 0)
        );
        assert!(
            event.detail.ends_with("; files kept for Other"),
            "{}",
            event.detail
        );
    }

    /// Anything changed since the plan stops the removal, deleting nothing.
    #[test]
    fn a_change_since_the_plan_stops_the_removal() {
        #[track_caller]
        fn check(changes: Value, want: &str) {
            let (qbit, log) = (two_finished(), Log::new());
            qbit.set("b", changes);
            let err = remove(qbit.client(), &log, &removal()).unwrap_err();
            assert!(
                err.contains(want) && err.contains("nothing was removed"),
                "{err}"
            );
            assert!(qbit.writes().is_empty());
        }
        check(
            json!({ "state": "downloading", "progress": 0.5, "amount_left": 1 }),
            "isn't finished right now",
        );
        check(
            json!({ "content_path": "/elsewhere/Done" }),
            "has moved since the plan",
        );
        check(json!({ "seeding_time": 60 }), "isn't done seeding any more");

        let gone = FakeQbit::new(vec![finished("a")]);
        let err = remove(gone.client(), &Log::new(), &removal()).unwrap_err();
        assert!(err.contains("no longer in qBittorrent"), "{err}");
    }

    #[test]
    fn says_how_far_a_failed_removal_got() {
        #[track_caller]
        fn check(qbit: &FakeQbit, log: &Log, want: &str) {
            let err = remove(qbit.client(), log, &removal()).unwrap_err();
            assert!(err.starts_with(want), "{err}");
        }
        let log = Log::new();
        // qBittorrent answers 200 to every delete, so the removal is checked.
        let stuck = two_finished();
        stuck.held.lock().unwrap().ignore_deletes = true;
        check(
            &stuck,
            &log,
            "qBittorrent still lists Done after removing it",
        );

        let failing = two_finished();
        failing.fail("delete", 500);
        check(&failing, &log, "removing Done: ");

        let dying = two_finished();
        dying.held.lock().unwrap().die_after_delete = true;
        check(&dying, &log, "checking Done was removed: ");

        assert!(
            log.last().is_none(),
            "nothing is recorded as removed until it's known to be"
        );

        let unlogged = "removed Done, but recording it failed: ";
        check(&two_finished(), &Log::unwritable(), unlogged);

        let unreachable = Arc::new(Client::new(&Server::unreachable(), Auth::default()));
        let err = remove(unreachable, &Log::new(), &removal()).unwrap_err();
        assert!(
            err.starts_with("checking Done with qBittorrent before removing it: "),
            "{err}"
        );
    }
}
