use std::collections::HashSet;
use std::sync::Mutex;

use super::reservations::Reservations;
use super::*;
use crate::config::{LabelAction, LabelRule, RemovalMode};
use crate::diskusage::{Usage, UsageMap, percent_used};
use crate::downloader::Torrent;
use crate::importcache::ImportKey;
use crate::logging::capture;
use crate::qbit;
use crate::time::days;
use crate::torrents::{Download, State};

/// An *arr app's queue and per-download history, and what it was asked.
struct FakeArr {
    server: Server,
    queue: Arc<Mutex<Vec<&'static str>>>,
    imported: Arc<Mutex<Vec<&'static str>>>,
}

impl FakeArr {
    /// `event` is the history event an import is recorded as.
    fn new(event: &'static str) -> FakeArr {
        let queue: Arc<Mutex<Vec<&str>>> = Arc::default();
        let imported: Arc<Mutex<Vec<&str>>> = Arc::default();
        let (queued, known) = (queue.clone(), imported.clone());
        let server = Server::new(move |request| {
            let records: Vec<Value> = match request.path.rsplit('/').next().unwrap() {
                "queue" => {
                    let queued = queued.lock().unwrap();
                    queued
                        .iter()
                        .map(|id| json!({ "downloadId": id }))
                        .collect()
                }
                "history" => {
                    let id = request.query("downloadId");
                    let known = known.lock().unwrap().contains(&id.as_str());
                    let record = json!({ "downloadId": id, "eventType": event });
                    known.then_some(record).into_iter().collect()
                }
                _ => return Reply::ok("[]"),
            };
            Reply::json(&json!({ "records": records, "totalRecords": records.len() }))
        });
        FakeArr {
            server,
            queue,
            imported,
        }
    }

    /// Every download whose history was asked for, sorted: lookups run at the same time,
    /// so their order means nothing.
    fn asked(&self) -> Vec<String> {
        let history = self
            .server
            .requests()
            .into_iter()
            .filter(|r| r.path.ends_with("/history"));
        let mut asked: Vec<String> = history.map(|r| r.query("downloadId")).collect();
        asked.sort();
        asked
    }
}

/// A download drive, seed storage, and downloads on them.
struct Fixture {
    setup: Setup,
    ssd: String,
    seed: String,
    radarr: FakeArr,
    torrents: Arc<Mutex<Vec<Value>>>,
    _qbit: Server,
}

impl Fixture {
    fn new() -> Fixture {
        let mut setup = Setup::new();
        let ssd = setup
            .tier("ssd", TierDomain::Downloads, TierRole::Hot)
            .paths[0]
            .clone();
        let seed = setup
            .tier("seed", TierDomain::Downloads, TierRole::Cold)
            .paths[0]
            .clone();
        let torrents_config = &mut setup.config.torrents;
        torrents_config.settle_days = 3;
        torrents_config.seed_label = "seed".into();
        let labels = [
            ("movies", "radarr"),
            ("tv", "sonarr"),
            ("music", "lidarr"),
            ("manual", ""),
        ];
        torrents_config.labels = labels
            .map(|(label, app)| LabelRule {
                label: label.into(),
                action: LabelAction::Move,
                imported_by: app.into(),
            })
            .into();

        let torrents: Arc<Mutex<Vec<Value>>> = Arc::default();
        let listed = torrents.clone();
        let qbit = Server::new(move |request| match request.path.as_str() {
            "/api/v2/torrents/info" => Reply::json(&json!(*listed.lock().unwrap())),
            "/api/v2/torrents/trackers" if request.query("hash") == "gone" => Reply::not_found(),
            "/api/v2/torrents/trackers" => {
                Reply::ok(r#"[{"url": "https://tracker.example.org/announce/KEY"}]"#)
            }
            _ => Reply::not_found(),
        });
        let radarr = FakeArr::new("downloadFolderImported");
        setup.connect("qbittorrent", &qbit.url);
        setup.connect("radarr", &radarr.server.url);
        Fixture {
            setup,
            ssd,
            seed,
            radarr,
            torrents,
            _qbit: qbit,
        }
    }

    /// Lists a download that finished and has been seeding since, its files not there.
    fn list(&self, hash: &str, name: &str, category: &str, folder: &str, finished_days_ago: i64) {
        self.torrents.lock().unwrap().push(json!({
            "hash": hash, "name": name, "state": "stalledUP", "category": category,
            "save_path": folder, "content_path": format!("{folder}/{name}"),
            "completion_on": Time::now().minus(days(finished_days_ago)).timestamp().as_second(),
            "seeding_time": finished_days_ago * 86400, "size": 1 << 20, "progress": 1.0,
        }));
    }

    /// The same, with its files.
    fn add(&self, hash: &str, name: &str, category: &str, folder: &str, finished_days_ago: i64) {
        self.list(hash, name, category, folder, finished_days_ago);
        fs::create_dir_all(format!("{folder}/{name}")).unwrap();
    }

    fn inventory(&self) -> DownloadsInventory {
        self.setup
            .engine()
            .build_downloads_inventory(Time::now(), true)
            .unwrap()
    }
}

fn find<'a>(inventory: &'a DownloadsInventory, hash: &str) -> &'a Download {
    inventory
        .downloads
        .iter()
        .find(|d| d.torrent.hash == hash)
        .unwrap()
}

#[track_caller]
fn check(inventory: &DownloadsInventory, hash: &str, state: State, reason: &str) {
    let d = find(inventory, hash);
    assert_eq!(d.state, state, "{hash}: {}", d.reason);
    assert!(d.reason.contains(reason), "{hash}: {}", d.reason);
}

#[test]
fn classifies_and_confirms_imports() {
    let f = Fixture::new();
    f.add("aaa", "Movie.Imported", "movies", &f.ssd, 7);
    f.add("bbb", "Movie.NotYet", "movies", &f.ssd, 7);
    f.add("ccc", "Movie.Queued", "movies", &f.ssd, 7);
    f.add("ddd", "Linux.ISO", "manual", &f.ssd, 7);
    f.add("eee", "Fresh.ISO", "manual", &f.ssd, 0);
    f.add("fff", "Parked", "seed", &f.seed, 7);
    f.radarr.queue.lock().unwrap().push("CCC");
    f.radarr.imported.lock().unwrap().push("AAA");
    let engine = f.setup.engine();

    // Without live checks, nothing is asked: imports not yet confirmed stay held, as on the
    // dashboard.
    let inventory = engine
        .build_downloads_inventory(Time::now(), false)
        .unwrap();
    assert!(f.radarr.asked().is_empty());
    check(&inventory, "aaa", State::Held, "not yet checked");

    let inventory = engine.build_downloads_inventory(Time::now(), true).unwrap();
    check(&inventory, "aaa", State::Ready, "");
    check(
        &inventory,
        "bbb",
        State::Held,
        "Radarr hasn't imported it yet",
    );
    check(&inventory, "ccc", State::Active, "Radarr's queue");
    check(&inventory, "ddd", State::Ready, "");
    check(&inventory, "eee", State::Waiting, "");
    check(&inventory, "fff", State::Parked, "");
    // Only the settled downloads not in the queue are asked about, upper-cased.
    assert_eq!(f.radarr.asked(), ["AAA", "BBB"]);
    let counts = inventory.count();
    assert_eq!((counts[&State::Ready], counts[&State::Parked]), (2, 1));

    // The confirmation is remembered, by later engines too; the "not yet" isn't.
    check(&f.inventory(), "aaa", State::Ready, "");
    assert_eq!(f.radarr.asked(), ["AAA", "BBB", "BBB"]);
}

/// Sonarr's and Lidarr's imports are confirmed from their own history and queue - Lidarr's
/// under its own event name - and while a label's importer isn't connected, its downloads
/// are held, naming the app.
#[test]
fn each_app_confirms_its_own_imports() {
    let f = Fixture::new();
    f.add("aaa", "Show.S01", "tv", &f.ssd, 7);
    f.add("bbb", "Album", "music", &f.ssd, 7);
    f.add("ccc", "Show.S02", "tv", &f.ssd, 7);
    let inventory = f.inventory();
    check(&inventory, "aaa", State::Held, "Sonarr isn't connected");
    check(&inventory, "bbb", State::Held, "Lidarr isn't connected");

    let (sonarr, lidarr) = (
        FakeArr::new("downloadFolderImported"),
        FakeArr::new("downloadImported"),
    );
    sonarr.imported.lock().unwrap().push("AAA");
    sonarr.queue.lock().unwrap().push("CCC");
    lidarr.imported.lock().unwrap().push("BBB");
    f.setup.connect("sonarr", &sonarr.server.url);
    f.setup.connect("lidarr", &lidarr.server.url);
    let inventory = f.inventory();
    check(&inventory, "aaa", State::Ready, "");
    check(&inventory, "bbb", State::Ready, "");
    check(&inventory, "ccc", State::Active, "Sonarr's queue");
}

/// Without qBittorrent's list, or any *arr app's queue, there's no telling what's
/// mid-import - so there's no inventory to plan from.
#[test]
fn an_unreadable_list_or_queue_fails_the_inventory() {
    let f = Fixture::new();
    let failing = Server::fixed(500, "boom");
    let build = |setup: &Setup| error(setup.engine().build_downloads_inventory(Time::now(), true));
    f.setup.connect("radarr", &failing.url);
    assert!(build(&f.setup).starts_with("reading radarr's queue: "));
    f.setup.connect("radarr", &f.radarr.server.url);
    f.setup.connect("qbittorrent", &Server::unreachable());
    assert!(build(&f.setup).starts_with("listing qBittorrent's downloads: "));

    let bare = Setup::new();
    assert!(build(&bare).starts_with("qBittorrent isn't connected"));
    let engine = bare.engine();
    assert!(!engine.downloads_enabled());
    assert!(engine.torrent_mover().is_err() && engine.remover().is_err());
}

/// A history lookup that fails holds that download back, naming the app - it doesn't fail
/// everything else.
#[test]
fn a_failed_import_check_holds_the_download() {
    let f = Fixture::new();
    f.add("aaa", "Movie", "movies", &f.ssd, 7);
    let broken = Server::new(|request| {
        if request.path.ends_with("/queue") {
            return Reply::ok(r#"{"records": [], "totalRecords": 0}"#);
        }
        Reply::status(503, "history unavailable")
    });
    f.setup.connect("radarr", &broken.url);
    check(&f.inventory(), "aaa", State::Held, "couldn't ask Radarr");
}

/// Remembering a confirmed import only saves asking again. When it can't be written the
/// download is still ready to move, and the log says why it'll be re-asked.
#[test]
fn an_unsaved_confirmation_still_counts() {
    let f = Fixture::new();
    f.add("aaa", "Movie", "movies", &f.ssd, 7);
    f.radarr.imported.lock().unwrap().push("AAA");
    f.setup.folder("config/coldarr-imports.json.tmp"); // in the way of every save
    check(&f.inventory(), "aaa", State::Ready, "");
    let path = f.setup.at("config/coldarr-imports.json.tmp");
    let want = "engine: remembering confirmed imports failed, they'll be checked again: ";
    assert!(capture::contains(&format!("{want}writing {path}")));
}

/// Finished downloads qBittorrent lists on a path Coldarr can't see at all point to a drive
/// mounted somewhere else in Coldarr - the path is marked, and a warning says so.
#[test]
fn notices_a_mismatched_mount() {
    let mut f = Fixture::new();
    f.setup.config.tiers[1].paths[0].push('/'); // however it's written
    f.add("aaa", "Visible", "manual", &f.ssd, 0);
    f.list("bbb", "Missing", "manual", &f.ssd, 0); // one is more likely deleted
    f.list("ccc", "Ghost1", "seed", &f.seed, 0);
    f.list("ddd", "Ghost2", "seed", &f.seed, 0);
    let inventory = f.inventory();
    assert_eq!(inventory.unseen, HashSet::from([f.seed.clone()]));
    assert_eq!(inventory.warnings.len(), 1);
    assert!(inventory.warnings[0].contains("can't see any of them"));

    // Only so many are looked for, however many there are.
    for n in 0..60 {
        f.list(&format!("e{n}"), &format!("Ghost {n}"), "seed", &f.seed, 0);
    }
    assert_eq!(f.inventory().unseen.len(), 1);

    // When the drive itself fails its check, that's the problem to report. Every download
    // on it is missing, but suggesting its mount is wrong would send someone looking in the
    // wrong place.
    fs::remove_dir(&f.seed).unwrap();
    let inventory = f.inventory();
    assert!(inventory.unseen.is_empty() && inventory.warnings.is_empty());
}

/// Not being able to look for a download's files isn't the same as them being missing, so
/// the download waits with the actual error as its reason.
#[test]
fn a_failed_look_is_not_a_missing_download() {
    let f = Fixture::new();
    f.list("aaa", "file/Movie", "manual", &f.ssd, 7);
    fs::write(format!("{}/file", f.ssd), "").unwrap(); // a file where a folder should be
    let inventory = f.inventory();
    let want = format!("checking {}/file/Movie: ", f.ssd);
    check(&inventory, "aaa", State::Held, &want);
    assert!(inventory.unseen.is_empty());
}

#[test]
fn moves_still_running_in_qbittorrent_are_reported() {
    let mut f = Fixture::new();
    let in_states = |states: &[&str]| {
        let names = ["TB", "TA", "TD", "TC", "TE"].iter().zip(states);
        *f.torrents.lock().unwrap() = names
            .map(|(name, state)| json!({ "hash": name, "name": name, "state": state }))
            .collect();
    };
    in_states(&["stalledUP"]);
    let engine = f.setup.engine();
    assert_eq!(engine.torrent_moves_in_flight().unwrap(), None);
    in_states(&[
        "moving",
        "checkingUP",
        "checkingResumeData",
        "allocating",
        "stalledUP",
    ]);
    let detail = engine.torrent_moves_in_flight().unwrap().unwrap();
    let want = "qBittorrent is still moving or checking 4 download(s) (TA, TB, TC, ...) - ";
    assert!(detail.starts_with(want), "{detail}");

    // Reported together with the *arr apps'.
    let busy = Server::fixed(200, r#"[{"name": "MoveMovie", "status": "started"}]"#);
    f.setup.connect("radarr", &busy.url);
    let detail = f.setup.engine().moves_in_flight().unwrap().unwrap();
    assert!(
        detail.starts_with("Radarr is still executing 1 move command(s)"),
        "{detail}"
    );
    assert!(detail.contains("qBittorrent is still moving"), "{detail}");

    // Unreachable is an error, never "idle".
    f.setup.connections.delete("radarr").unwrap();
    f.setup.connect("qbittorrent", &Server::unreachable());
    let err = error(f.setup.engine().moves_in_flight());
    assert!(
        err.starts_with("checking qBittorrent for in-flight moves: "),
        "{err}"
    );

    // Connected but with no downloads tier, Coldarr never moves anything through
    // qBittorrent, so it isn't asked: even unreachable, it holds nothing up.
    f.setup.config.tiers.clear();
    assert_eq!(f.setup.engine().moves_in_flight().unwrap(), None);
}

fn on_disk(path: &str, device_id: Option<u64>, used: Option<u64>) -> (String, PathStatus) {
    let usage = used.map(|used| Usage {
        total_bytes: 1000,
        used_bytes: used,
        free_bytes: 1000 - used,
        used_percent: percent_used(used, 1000 - used),
        ..Usage::default()
    });
    let status = PathStatus {
        tier: Tier::default(),
        path: path.into(),
        usage: usage.ok_or("gone".into()),
        device_id,
    };
    (path.into(), status)
}

fn unfinished(state: &str, save_path: &str, name: &str, amount_left: i64) -> Torrent {
    Torrent {
        state: qbit::state(state),
        save_path: save_path.into(),
        content_path: format!("{save_path}/{name}"),
        amount_left,
        progress: 0.5,
        ..Torrent::default()
    }
}

#[test]
fn reserves_what_is_still_to_be_written() {
    let setup = Setup::new();
    let ssd = setup.folder("downloads");
    setup.folder("downloads/Partial");
    let device = crate::diskusage::device_id(&ssd).unwrap();
    let storage = Storage(
        [
            on_disk(&ssd, Some(device), Some(100)),
            on_disk("/elsewhere", None, Some(950)),
            on_disk("/dead", None, None),
            on_disk("/other", Some(u64::MAX), Some(1)),
            on_disk("/other/deeper", Some(u64::MAX - 1), Some(1)),
        ]
        .into(),
    );
    let done = Torrent {
        progress: 1.0,
        ..unfinished("stalledUP", &ssd, "Done", 0)
    };
    let reserved = Reservations::of(
        &[
            unfinished("downloading", &ssd, "Partial", 300),
            unfinished("queuedDL", &ssd, "Not started", 50),
            unfinished("stoppedDL", &ssd, "Paused", 1000),
            unfinished("error", &ssd, "Errored", 1000),
            done,
            unfinished("downloading", "/nowhere/at/all", "Unplaceable", 1000),
            unfinished("downloading", "/elsewhere/sub", "By path only", 70),
            // Headed for a folder qBittorrent hasn't made yet, on a drive that's known.
            unfinished("queuedDL", "/other/deeper/new", "Queued", 40),
        ],
        &storage,
    );
    let want = [
        ("/elsewhere", 70),
        ("/other/deeper", 40),
        (ssd.as_str(), 350),
    ];
    let want: std::collections::BTreeMap<String, i64> =
        want.map(|(path, bytes)| (path.to_string(), bytes)).into();
    assert_eq!(reserved.0, want);

    // Only the paths asked about are answered for.
    assert!(reserved.apply(UsageMap::new()).is_empty());
    let usage = reserved.apply(storage.usable_usage());
    assert_eq!((usage[&ssd].used_bytes, usage[&ssd].free_bytes), (450, 550));
    assert_eq!(usage[&ssd].used_percent, 45.0);
    let over = &usage["/elsewhere"];
    assert_eq!(
        (over.used_bytes, over.free_bytes),
        (1020, 0),
        "more than there's room for"
    );
}

/// A download is counted against every tier path on the disk it's going to.
#[test]
fn reserves_on_every_path_of_a_disk() {
    let storage = Storage(
        [
            on_disk("/no-such-downloads", Some(u64::MAX), Some(1)),
            on_disk("/no-such-media", Some(u64::MAX), Some(1)),
        ]
        .into(),
    );
    let queued = unfinished("queuedDL", "/no-such-downloads/new", "Queued", 40);
    let reserved = Reservations::of(&[queued], &storage);
    assert_eq!(reserved.0.values().collect::<Vec<_>>(), [&40, &40]);
}

/// Seed storage counts as wedged only when what Coldarr doesn't manage fills it past its max
/// on its own.
#[test]
fn seed_storage_is_wedged_by_what_coldarr_cannot_move() {
    let f = Fixture::new();
    f.add("aaa", "Any", "seed", &f.seed, 7);
    let mut inventory = f.inventory();
    let on = |path: &str, state: State, size: i64| {
        let mut d = inventory.downloads[0].clone();
        d.place.as_mut().unwrap().path = path.into();
        d.state = state;
        d.torrent.size = size;
        d
    };
    let downloads = vec![
        // 500 of its 950 used bytes are Coldarr's to manage.
        on("/seed", State::Parked, 500),
        // Only an ignored download, which can't be counted on.
        on("/seed2", State::Ignored, 500),
        // Cross-seeds count their shared files twice, coming to more than the drive holds.
        // All of it is Coldarr's.
        on("/seed3", State::Parked, 600),
        on("/seed3", State::Parked, 600),
    ];
    inventory.downloads = downloads;
    let paths = ["/downloads", "/seed/", "/seed2", "/seed3", "/dead"];
    inventory.tiers[0].paths = vec![paths[0].into()];
    inventory.tiers[1].paths = paths[1..].iter().map(|p| p.to_string()).collect();
    inventory.tiers[1].max_used_percent = 90.0;
    let statuses = paths.map(|path| on_disk(path, None, (path != "/dead").then_some(950)));
    inventory.storage = Storage(statuses.into());
    assert!(inventory.wedged().into_iter().eq([("/seed2", 950)]));
}

#[test]
fn plans_moves_to_seed_storage() {
    let mut f = Fixture::new();
    f.add("aaa", "Linux.ISO", "manual", &f.ssd, 7);
    let partial = f.setup.folder("ssd/Partial");
    f.torrents.lock().unwrap().push(json!({
        "hash": "bbb", "name": "Partial", "state": "downloading", "category": "manual",
        "save_path": f.ssd, "content_path": partial, "amount_left": 3_i64 << 30, "progress": 0.5,
    }));
    let plan = f.setup.engine().build_downloads_plan(&f.inventory());
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(
        plan.entries[0].new_content_path,
        format!("{}/Linux.ISO", f.seed)
    );
    let held_back = format!("3.0 GB is held back on {}", f.ssd);
    assert!(
        plan.warnings.iter().any(|w| w.starts_with(&held_back)),
        "{:?}",
        plan.warnings
    );

    // Seed storage capped below what's there, none of it Coldarr's.
    f.setup.config.tiers[1].max_used_percent = 0.0001;
    f.setup.config.tiers[1].target_used_percent = 0.0001;
    let plan = f.setup.engine().build_downloads_plan(&f.inventory());
    assert!(plan.entries.is_empty());
    let full = format!("{} is full of content Coldarr can't move: ", f.seed);
    assert!(
        plan.warnings.iter().any(|w| w.starts_with(&full)),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn scans_trackers() {
    let f = Fixture::new();
    *f.torrents.lock().unwrap() = vec![
        json!({ "hash": "aaa", "name": "A" }),
        json!({ "hash": "gone", "name": "B", "tracker": "https://live.example.com/announce/KEY" }),
    ];
    let engine = f.setup.engine();
    let (looked, result) = engine.scan_trackers(Time::now());
    result.unwrap();
    assert_eq!(looked, 1, "one vanished between the list and its lookup");
    let trackers = engine.trackers.get();
    assert_eq!(trackers.hosts("aaa").unwrap(), ["tracker.example.org"]);
    assert!(
        trackers
            .seen
            .keys()
            .eq(["live.example.com", "tracker.example.org"])
    );

    f.setup.connect("qbittorrent", &Server::unreachable());
    let err = error(f.setup.engine().scan_trackers(Time::now()).1);
    assert!(
        err.starts_with("listing qBittorrent's downloads: "),
        "{err}"
    );
    let err = error(Setup::new().engine().scan_trackers(Time::now()).1);
    assert!(err.starts_with("qBittorrent isn't connected"), "{err}");
}

#[test]
fn plans_removals_once_switched_on() {
    let mut f = Fixture::new();
    f.add("aaa", "Done.ISO", "manual", &f.ssd, 30);
    f.add("bbb", "Young.ISO", "manual", &f.ssd, 7);
    f.setup.config.torrents.seeding.min_seed_days = 14;
    f.setup.engine().scan_trackers(Time::now()).1.unwrap();
    let inventory = f.inventory();
    // Off: nothing, whatever's done.
    let plan = f.setup.engine().plan_removals(&inventory).unwrap();
    assert!(plan.removals.is_empty());

    f.setup.config.torrents.removal.mode = RemovalMode::Remove;
    let engine = f.setup.engine();
    let plan = engine.plan_removals(&inventory).unwrap();
    let names: Vec<&str> = plan.removals.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["Done.ISO"], "only the one past 14+7 days");
    // And the move planner leaves it for removal.
    let moves = engine.build_downloads_plan(&inventory);
    let names: Vec<&str> = moves.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Young.ISO"]);
    assert_eq!(engine.remover().unwrap().seeding.min_seed_days, 14);

    // The library guard can't run without every library: refuse. Moves go ahead as if
    // removal were off.
    let failing = Server::fixed(503, "down");
    f.setup.connect("sonarr", &failing.url);
    let engine = f.setup.engine();
    let err = error(engine.plan_removals(&inventory));
    assert!(
        err.starts_with("reading sonarr's library, needed to be sure"),
        "{err}"
    );
    assert_eq!(engine.build_downloads_plan(&inventory).entries.len(), 2);
}

/// The removal guard checks downloads against every folder Radarr, Sonarr and Lidarr manage,
/// and an item with no folder yet has nothing to protect.
#[test]
fn library_folders_come_from_every_app() {
    let setup = Setup::new();
    let items = r#"[{"id": 1, "path": "/media/Movie A"}, {"id": 2}]"#;
    let radarr = Server::fixed(200, items);
    let sonarr = Server::fixed(200, r#"[{"id": 1, "path": "/media/Show A"}]"#);
    let lidarr = Server::fixed(200, r#"[{"path": "/music/Artist A"}]"#);
    setup.connect("radarr", &radarr.url);
    setup.connect("sonarr", &sonarr.url);
    setup.connect("lidarr", &lidarr.url);
    assert_eq!(Setup::new().engine().library_paths().unwrap(), [""; 0]);
    let folders = setup.engine().library_paths().unwrap();
    assert_eq!(
        folders,
        ["/media/Movie A", "/media/Show A", "/music/Artist A"]
    );
}

/// A label can name an app Coldarr has never heard of, in a config edited by hand.
#[test]
fn an_unknown_app_confirms_nothing() {
    let key = ImportKey {
        app: "plex".into(),
        hash: "aaa".into(),
    };
    let engine = Fixture::new().setup.engine();
    assert_eq!(error(engine.imported(&key)), "plex isn't connected");
}

#[test]
fn downloads_need_no_arr_app() {
    let f = Fixture::new();
    f.add("aaa", "Linux.ISO", "manual", &f.ssd, 7);
    f.setup.connections.delete("radarr").unwrap();
    check(&f.inventory(), "aaa", State::Ready, "");
}
