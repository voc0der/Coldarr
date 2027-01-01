use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::env::testing;
use crate::history;
use crate::model::MediaItem;
use crate::mover::{self, Lock};
use crate::planner::MoveEntry;
use crate::secrets::Connection;
use crate::testclients::{Deluge, Plex, Transmission, password};
use crate::testserver::{Reply, Request, Server};

/// What a command printed, and how it ended.
#[derive(Debug)]
struct Ran {
    out: String,
    err: String,
    result: Result<(), String>,
}

impl Ran {
    /// The output of a command that has to work.
    #[track_caller]
    fn ok(self) -> String {
        assert_eq!(self.result, Ok(()), "{}{}", self.out, self.err);
        self.out
    }

    /// Checks that a command failed with an error containing `want`, and printed nothing.
    #[track_caller]
    fn fails(self, want: &str) {
        let err = self.result.expect_err("the command should have failed");
        assert!(err.contains(want), "{err:?} doesn't contain {want:?}");
        assert_eq!(self.out, "");
    }
}

/// Runs a command line the way `main` does, with `input` to read.
fn run_with_input(args: &[&str], input: &str) -> Ran {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let result = match Cli::try_parse_from([&["coldarr"], args].concat()) {
        Err(err) => Err(err.to_string()),
        Ok(cli) => {
            let mut session = Session::new(
                cli.config,
                Box::new(&mut out),
                Box::new(&mut err),
                Box::new(Cursor::new(input)),
            );
            session.run(cli.command).map_err(|err| format!("{err:#}"))
        }
    };
    let text = |bytes| String::from_utf8(bytes).unwrap();
    Ran {
        out: text(out),
        err: text(err),
        result,
    }
}

fn run(args: &[&str]) -> Ran {
    run_with_input(args, "")
}

/// A config with a hot and a cold tier on fresh directories, scored so that a long-held
/// movie is planned for cold storage.
struct Setup {
    dir: TempDir,
    config: String,
    hot: String,
    cold: String,
}

impl Setup {
    fn new() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let (config, hot, cold) = (path("coldarr.yaml"), path("hot"), path("cold"));
        fs::create_dir(&hot).unwrap();
        fs::create_dir(&cold).unwrap();
        let yaml = format!(
            r#"tiers:
  - name: hot1
    role: hot
    paths: [{hot:?}]
    media_types: [movie, tv]
  - name: cold1
    role: cold
    paths: [{cold:?}]
    media_types: [movie, tv]
    max_used_percent: 99.9
    target_used_percent: 99.5
policy:
  cold_score_threshold: 20
  min_move_size_gb: 0.001
history:
  path: {:?}
"#,
            path("history.json")
        );
        fs::write(&config, yaml).unwrap();

        // Moves confirm on the first check rather than waiting minutes for real disk
        // growth.
        testing::set("COLDARR_SETTLE_CHECK_INTERVAL", "10ms");
        testing::set("COLDARR_SETTLE_STABLE_CHECKS", "1");
        testing::set("COLDARR_SETTLE_MAX_WAIT", "3s");
        Setup {
            dir,
            config,
            hot,
            cold,
        }
    }

    fn dir(&self) -> &str {
        self.dir.path().to_str().unwrap()
    }

    /// Runs a command with this config, answering any question with `input`.
    fn answer(&self, args: &[&str], input: &str) -> Ran {
        run_with_input(&[&["--config", &self.config], args].concat(), input)
    }

    fn run(&self, args: &[&str]) -> Ran {
        self.answer(args, "")
    }

    fn connect(&self, app: &str, url: &str) {
        let set = ["connections", "set", app, "--url", url, "--api-key", "test"];
        self.run(&set).ok();
    }

    /// Makes the connection store impossible to open, by putting a directory where its
    /// key goes.
    fn break_connection_store(&self) {
        let key = self.dir.path().join(".coldarr.key");
        let _ = fs::remove_file(&key);
        fs::create_dir(key).unwrap();
    }
}

/// The slice of Radarr's API the CLI uses, for a library of one movie - "Movie A" - that
/// starts under `root` and moves wherever an editor request sends it.
#[derive(Clone, Default)]
struct Radarr {
    root: String,
    /// The root folder of each move requested.
    moves: Vec<String>,
    /// How many move commands are running.
    moving: usize,
    commands_down: bool,
    movies_down: bool,
    moves_fail: bool,
}

impl Radarr {
    fn start(root: &str) -> (Arc<Mutex<Radarr>>, Server) {
        let radarr = Radarr {
            root: root.into(),
            ..Radarr::default()
        };
        let radarr = Arc::new(Mutex::new(radarr));
        let state = radarr.clone();
        (
            radarr,
            Server::new(move |r| state.lock().unwrap().answer(r)),
        )
    }

    fn answer(&mut self, request: &Request) -> Reply {
        let movie = json!({
            "id": 1, "title": "Movie A", "titleSlug": "movie-a-2020",
            "path": format!("{}/Movie A", self.root), "rootFolderPath": self.root,
            "monitored": true, "hasFile": true, "status": "released",
            "added": "2020-01-01T00:00:00Z", "sizeOnDisk": 5_000_000,
        });
        let down = Reply::status(500, "database is locked");
        match (
            request.method.as_str(),
            request.path.trim_start_matches("/api/v3/"),
        ) {
            ("GET", "movie") if self.movies_down => down,
            ("GET", "movie") => Reply::json(&json!([movie])),
            ("GET", "movie/1") => Reply::json(&movie),
            ("GET", "queue") => Reply::ok(r#"{"records": []}"#),
            ("GET", "system/status") => Reply::ok(r#"{"version": "5.3.0"}"#),
            ("GET", "command") if self.commands_down => down,
            ("GET", "command") => {
                let command = json!({"id": 1, "name": "MoveMovie", "status": "started"});
                Reply::json(&json!(vec![command; self.moving]))
            }
            ("POST", "command") | ("GET", "command/1") => {
                Reply::ok(r#"{"id": 1, "status": "completed"}"#)
            }
            ("PUT", "movie/editor") if self.moves_fail => {
                Reply::status(500, "destination not writable")
            }
            ("PUT", "movie/editor") => {
                self.root = request.json()["rootFolderPath"].as_str().unwrap().into();
                self.moves.push(self.root.clone());
                Reply::ok("[]")
            }
            _ => Reply::ok("[]"),
        }
    }
}

#[track_caller]
fn contains_all(out: &str, wanted: &[&str]) {
    for want in wanted {
        assert!(out.contains(want), "{want:?} is missing from:\n{out}");
    }
}

#[test]
fn the_command_line_is_consistent() {
    Cli::command().debug_assert();
    let help = run(&[]).ok();
    contains_all(
        &help,
        &["Coldarr analyzes disk usage", "apply", "--config <FILE>"],
    );
    assert_eq!(
        run(&["version"]).ok(),
        concat!(env!("COLDARR_VERSION"), "\n")
    );
    run(&["frobnicate"]).fails("unrecognized subcommand 'frobnicate'");
    contains_all(
        &run(&["completion", "bash"]).ok(),
        &["_coldarr()", "connections"],
    );
}

#[test]
fn the_config_defaults_to_the_environment() {
    let session = |config: Option<&str>| {
        let (out, err) = (Box::new(io::sink()), Box::new(io::sink()));
        let session = Session::new(config.map(String::from), out, err, Box::new(io::empty()));
        session.config_path
    };
    testing::unset("COLDARR_CONFIG");
    assert_eq!(session(None), "coldarr.yaml");
    testing::set("COLDARR_CONFIG", "/config/coldarr.yaml");
    assert_eq!(session(None), "/config/coldarr.yaml");
    assert_eq!(session(Some("other.yaml")), "other.yaml");

    // The connection store is created beside it.
    let dir = tempfile::tempdir().unwrap();
    testing::set(
        "COLDARR_CONFIG",
        dir.path().join("coldarr.yaml").to_str().unwrap(),
    );
    run(&["connections", "list"]).ok();
    assert!(dir.path().join(".coldarr.key").exists());
}

#[test]
fn a_library_and_a_valid_config_are_needed() {
    let setup = Setup::new();
    setup
        .run(&["report"])
        .fails("no Radarr or Sonarr connection is configured");
    fs::write(&setup.config, "tiers: []\n").unwrap();
    setup
        .run(&["plan"])
        .fails("at least one tier must be configured");
}

/// Carrying on would mean planning with no connections, or with every cooldown
/// forgotten.
#[test]
fn unreadable_state_stops_every_command() {
    let setup = Setup::new();
    fs::write(setup.dir.path().join("history.json"), "[{").unwrap();
    setup.run(&["plan"]).fails("parsing history");
    setup.break_connection_store();
    for command in ["report", "plan", "apply"] {
        setup.run(&[command]).fails("reading encryption key");
    }
}

#[test]
fn an_unreadable_library_stops_every_command() {
    let setup = Setup::new();
    let (radarr, server) = Radarr::start(&setup.hot);
    setup.connect("radarr", &server.url);
    radarr.lock().unwrap().movies_down = true;
    for args in [&["report"][..], &["plan"], &["apply", "--yes"]] {
        setup.run(args).fails("GET /api/v3/movie");
    }
    assert!(radarr.lock().unwrap().moves.is_empty());
}

#[test]
fn reports_and_plans_change_nothing() {
    let setup = Setup::new();
    let (radarr, server) = Radarr::start(&setup.hot);
    setup.connect("radarr", &server.url);

    let out = setup.run(&["report"]).ok();
    let counts = "Inventory: 1 items (0 protected, 0 hot, 1 cold candidates)";
    contains_all(&out, &["hot1", "cold1", counts, "Movie A", "Warnings:"]);

    let out = setup.run(&["plan"]).ok();
    let to = format!("cold1 ({})", setup.cold);
    contains_all(
        &out,
        &["Movie A", &to, "1 items", "Projected usage after plan"],
    );

    assert!(radarr.lock().unwrap().moves.is_empty());
}

#[test]
fn applies_after_confirmation() {
    let setup = Setup::new();
    let (radarr, server) = Radarr::start(&setup.hot);
    setup.connect("radarr", &server.url);

    // Anything but y/yes at the prompt leaves everything alone.
    for answer in ["n\n", "\n", "", "yep\n"] {
        let out = setup.answer(&["apply"], answer).ok();
        contains_all(
            &out,
            &["Proceed with 1 move(s)? [y/N]: Aborted - no changes made.\n"],
        );
    }
    assert!(radarr.lock().unwrap().moves.is_empty());

    let out = setup.answer(&["apply"], "YES\n").ok();
    let moving = format!("  moving:  Movie A -> {}\n  done:    Movie A\n", setup.cold);
    contains_all(&out, &[&moving, "\nMoved 1 item(s).\n"]);
    assert_eq!(radarr.lock().unwrap().moves, [setup.cold.as_str()]);
    let history = history::Store::load(&format!("{}/history.json", setup.dir())).unwrap();
    let records = history.all();
    assert_eq!(records.len(), 1);
    assert_eq!(
        (records[0].title.as_str(), records[0].to_tier.as_str()),
        ("Movie A", "cold1")
    );

    // Movie A now sits on cold storage, so there's nothing left to do.
    let out = setup.run(&["apply", "--yes"]).ok();
    contains_all(&out, &["\nNothing to do.\n"]);
}

/// Everything that makes a run unsafe is checked before anything moves.
#[test]
fn refuses_unsafe_starts() {
    let refused = |want: &str, make_unsafe: fn(&Setup, &mut Radarr) -> Option<Lock>| {
        let setup = Setup::new();
        let (radarr, server) = Radarr::start(&setup.hot);
        setup.connect("radarr", &server.url);
        let _lock = make_unsafe(&setup, &mut radarr.lock().unwrap());
        let err = setup.run(&["apply", "--yes"]).result.unwrap_err();
        assert!(err.contains(want), "{err}");
        assert!(radarr.lock().unwrap().moves.is_empty());
    };
    // Possibly started by a Coldarr that has since died.
    let running = "refusing to plan or apply: Radarr is still executing 2 move command(s)";
    refused(running, |_, radarr| {
        radarr.moving = 2;
        None
    });
    refused("checking radarr for in-flight moves", |_, radarr| {
        radarr.commands_down = true;
        None
    });
    refused("storage unavailable", |setup, _| {
        fs::remove_dir(&setup.cold).unwrap();
        None
    });
    refused("another apply is already running", |setup, _| {
        Some(Lock::acquire(setup.dir()).unwrap())
    });
}

#[test]
fn failed_moves_fail_the_command() {
    let setup = Setup::new();
    let (radarr, server) = Radarr::start(&setup.hot);
    setup.connect("radarr", &server.url);
    radarr.lock().unwrap().moves_fail = true;

    let ran = setup.run(&["apply", "-y"]);
    assert_eq!(ran.result, Err("1 move(s) failed".to_string()));
    let failed = "Failed to move 1 item(s):\n  - Movie A: ";
    contains_all(
        &ran.out,
        &["  failed:  Movie A: ", "Moved 0 item(s).", failed],
    );
}

/// A move is announced when it starts and when it ends, and nothing is printed in
/// between however long it takes.
#[test]
fn progress_is_printed_as_it_changes() {
    let setup = Setup::new();
    let engine = Engine::new(
        Arc::new(Config::with_defaults()),
        &secrets::Store::load_or_create(setup.dir()).unwrap(),
    );
    let entry = MoveEntry {
        item: MediaItem {
            id: 1,
            title: "Movie A".into(),
            ..MediaItem::default()
        },
        from_tier: "hot".into(),
        from_role: crate::model::TierRole::Hot,
        from_path: "/hot".into(),
        to_tier: "cold".into(),
        to_path: "/cold".into(),
        phase: 0,
        max_used_percent: 95.0,
        score: 0.0,
        reasons: Vec::new(),
    };
    let options = mover::Options {
        check_storage: Some(Arc::new(|| {
            std::thread::sleep(Duration::from_millis(200));
            Err(anyhow!("drive unplugged"))
        })),
        ..mover::Options::default()
    };
    let progress = mover::run(
        engine.unwrap().arr_mover(None),
        &[entry],
        &BTreeMap::new(),
        options,
    );

    let mut out = Vec::new();
    let sink = || Box::new(io::sink());
    Session::new(None, Box::new(&mut out), sink(), Box::new(io::empty())).follow(&progress);
    let want = "  moving:  Movie A -> /cold\n  failed:  Movie A: drive unplugged\n";
    assert_eq!(String::from_utf8(out).unwrap(), want);
}

/// Each move is reported to Jellyfin, and apply waits for it to pick the moved item up at
/// its new path before it exits.
#[test]
fn finishes_jellyfins_refresh() {
    let setup = Setup::new();
    let (_radarr, server) = Radarr::start(&setup.hot);
    setup.connect("radarr", &server.url);
    testing::set("COLDARR_JELLYFIN_RESOLVE_INTERVAL", "10ms");
    testing::set("COLDARR_JELLYFIN_RESOLVE_TIMEOUT", "3s");
    let moved = format!("{}/Movie A/Movie A.mkv", setup.cold);
    let jellyfin = Server::new(move |request| match request.path.as_str() {
        "/Users" => Reply::ok(r#"[{"Id": "u1"}]"#),
        "/Users/u1/Items" if request.query("Filters") == "IsFavorite" => {
            Reply::ok(r#"{"Items": []}"#)
        }
        "/Users/u1/Items" => {
            let item = json!({"Id": "jf-movie-a", "Type": "Movie", "Path": moved});
            Reply::json(&json!({ "Items": [item] }))
        }
        _ => Reply::status(204, ""),
    });
    setup.connect("jellyfin", &jellyfin.url);

    let out = setup.run(&["apply", "--yes"]).ok();
    contains_all(
        &out,
        &["Finishing Jellyfin's refresh of the moved items..."],
    );
    let paths: Vec<String> = jellyfin.requests().into_iter().map(|r| r.path).collect();
    let refreshed: Vec<&String> = paths.iter().filter(|p| p.ends_with("/Refresh")).collect();
    assert_eq!(refreshed, ["/Items/jf-movie-a/Refresh"]);
}

/// The files have moved whether or not Jellyfin could be told, so apply still succeeds -
/// but says on stderr what Jellyfin missed.
#[test]
fn jellyfin_trouble_is_only_a_warning() {
    let setup = Setup::new();
    let (radarr, server) = Radarr::start(&setup.hot);
    setup.connect("radarr", &server.url);
    testing::set("COLDARR_JELLYFIN_RESOLVE_INTERVAL", "10ms");
    testing::set("COLDARR_JELLYFIN_RESOLVE_TIMEOUT", "50ms");
    // Favorites can be read, which a plan can't do without, and nothing else.
    let jellyfin = Server::new(|request| match request.path.as_str() {
        "/Users" => Reply::ok(r#"[{"Id": "u1"}]"#),
        _ if request.query("Filters") == "IsFavorite" => Reply::ok(r#"{"Items": []}"#),
        _ => Reply::status(500, "boom"),
    });
    setup.connect("jellyfin", &jellyfin.url);

    let ran = setup.run(&["apply", "--yes"]);
    contains_all(&ran.err, &["warning: jellyfin update: "]);
    contains_all(&ran.ok(), &["Moved 1 item(s)."]);
    assert_eq!(radarr.lock().unwrap().moves, [setup.cold.as_str()]);
}

/// A connection's whole life from the command line.
#[test]
fn connections_are_stored_listed_tested_and_deleted() {
    let setup = Setup::new();
    let (_radarr, server) = Radarr::start("/hot");
    let run = |args: &[&str]| setup.run(&[&["connections"], args].concat());

    let list = run(&["list"]).ok();
    let want = conncheck_apps()
        .map(|app| format!("{app:<12} not configured\n"))
        .concat();
    assert_eq!(list, want);

    let set = run(&[
        "set",
        "radarr",
        "--url",
        &server.url,
        "--api-key",
        "abcd1234",
    ])
    .ok();
    assert_eq!(set, "saved radarr connection\n");
    let jellyfin = [
        "set",
        "jellyfin",
        "--url",
        "http://jf:8096",
        "--api-key",
        "jf",
        "--disabled",
    ];
    run(&jellyfin).ok();

    // A whole API key is never printed.
    let list = run(&["list"]).ok();
    let radarr = format!(
        "radarr       {} (source: stored, enabled: true, key: ****1234)\n",
        server.url
    );
    contains_all(
        &list,
        &[
            &radarr,
            "http://jf:8096 (source: stored, enabled: false, key: **)\n",
        ],
    );

    let test = run(&["test", "radarr"]).ok();
    assert_eq!(test, "radarr: connected (version 5.3.0, source: stored)\n");
    contains_all(
        &run(&["delete", "radarr"]).ok(),
        &["deleted stored radarr connection"],
    );
    run(&["test", "radarr"]).fails("radarr is not configured");

    // One that doesn't answer properly fails its test, naming the app.
    let failing = Server::fixed(401, "Unauthorized");
    setup.connect("sonarr", &failing.url);
    let err = run(&["test", "sonarr"]).result.unwrap_err();
    assert!(err.starts_with("sonarr: ") && err.contains("401"), "{err}");
}

fn conncheck_apps() -> [&'static str; 8] {
    [
        "radarr",
        "sonarr",
        "lidarr",
        "jellyfin",
        "plex",
        "qbittorrent",
        "deluge",
        "transmission",
    ]
}

#[test]
fn bad_connection_input_is_refused() {
    let setup = Setup::new();
    for (args, want) in [
        (
            "set emby --url http://emby:8096 --api-key k",
            "invalid value 'emby' for '<APP>'",
        ),
        ("set radarr --api-key k", "--url <URL>"),
        ("set radarr --url= --api-key k", "--url <URL>"),
        (
            "set radarr --url http://radarr:7878",
            "--api-key is required for radarr",
        ),
        (
            "set lidarr --url http://lidarr:8686",
            "--api-key is required for lidarr",
        ),
        (
            "set plex --url http://plex:32400",
            "--api-key is required for plex",
        ),
        (
            "set radarr --url http://r:7878 --api-key k --username u",
            "radarr has no use for --username",
        ),
        (
            "set radarr --url http://r:7878 --api-key k --password p",
            "radarr has no use for --password",
        ),
        ("set qbittorrent --username admin", "--url <URL>"),
        (
            "set qbittorrent --url http://q:8080 --password p",
            "--password needs --username",
        ),
        (
            "set transmission --url http://t:9091 --password p",
            "--password needs --username",
        ),
        (
            "set transmission --url http://t:9091 --api-key k",
            "transmission has no use for --api-key",
        ),
        (
            "set deluge --url http://d:8112 --username u --password p",
            "deluge has no use for --username",
        ),
        ("test emby", "invalid value 'emby' for '<APP>'"),
        ("delete emby", "invalid value 'emby' for '<APP>'"),
        ("set --url http://r:7878", "<APP>"),
    ] {
        let args: Vec<&str> = ["connections"].into_iter().chain(args.split(' ')).collect();
        setup.run(&args).fails(want);
    }
}

/// "saved" is only ever printed once it has been.
#[test]
fn connection_store_failures_fail_the_command() {
    let setup = Setup::new();
    let set = [
        "connections",
        "set",
        "radarr",
        "--url",
        "http://r:7878",
        "--api-key",
        "k",
    ];
    let delete = ["connections", "delete", "radarr"];
    setup.run(&set).ok();

    // Readable, but a directory is in the way of every save.
    fs::create_dir(setup.dir.path().join("connections.enc.json.tmp")).unwrap();
    for args in [&set[..], &delete] {
        setup.run(args).fails("writing");
    }
    setup.break_connection_store();
    for args in [
        &set[..],
        &delete,
        &["connections", "list"],
        &["connections", "test", "radarr"],
    ] {
        setup.run(args).fails("reading encryption key");
    }
}

/// Only the web GUI sets a connection's External URL, so `connections set` must leave it
/// alone rather than replace the whole stored connection.
#[test]
fn setting_a_connection_keeps_its_external_url() {
    let setup = Setup::new();
    let store = || secrets::Store::load_or_create(setup.dir()).unwrap();
    let conn = |url: &str, key: &str| Connection {
        url: url.into(),
        api_key: key.into(),
        enabled: true,
        external_url: "https://radarr.example.com".into(),
        ..Connection::default()
    };
    store()
        .set("radarr", conn("http://old:7878", "old"))
        .unwrap();
    setup.connect("radarr", "http://radarr:7878");
    assert_eq!(
        store().get("radarr"),
        Some(conn("http://radarr:7878", "test"))
    );
}

/// qBittorrent saves with a URL alone or with a login, and listing shows the username but
/// never the password.
#[test]
fn qbittorrent_signs_in_with_a_login() {
    let setup = Setup::new();
    let set = [
        "connections",
        "set",
        "qbittorrent",
        "--url",
        "http://q:8080",
    ];
    let login = ["--username", "admin", "--password", "hunter2"];
    setup.run(&[&set[..], &login].concat()).ok();
    let list = setup.run(&["connections", "list"]).ok();
    let want = "http://q:8080 (source: stored, enabled: true, key: (none), login: admin)\n";
    contains_all(&list, &[want]);
    assert!(!list.contains("hunter2"), "{list}");
    let store = secrets::Store::load_or_create(setup.dir()).unwrap();
    assert_eq!(store.get("qbittorrent").unwrap().password, "hunter2");

    // A URL alone is enough when its WebUI skips authentication.
    setup.run(&set).ok();
    contains_all(
        &setup.run(&["connections", "list"]).ok(),
        &["login: (none))"],
    );
}

/// Each download client is stored with what it takes, and tested the same way.
#[test]
fn deluge_and_transmission_sign_in_their_own_way() {
    let setup = Setup::new();
    let (deluge, transmission) = (Deluge::new(), Transmission::new());
    deluge.state().password = "secret";
    transmission.state().login = "Basic YWRtaW46c2VjcmV0".into();
    let run = |args: &[&str]| setup.run(&[&["connections"], args].concat());
    let (deluge, transmission) = (&*deluge.server.url, &*transmission.server.url);
    let (user, password) = (["--username", "admin"], ["--password", "secret"]);
    run(&[&["set", "deluge", "--url", deluge], &password[..]].concat()).ok();
    let set = ["set", "transmission", "--url", transmission];
    run(&[&set[..], &user, &password].concat()).ok();
    let list = run(&["list"]).ok();
    contains_all(
        &list,
        &[
            &format!("{deluge} (source: stored, enabled: true, password: **cret)\n"),
            &format!("{transmission} (source: stored, enabled: true, login: admin)\n"),
        ],
    );
    for (app, version) in [("deluge", "2.1.1"), ("transmission", "4.0.6")] {
        let want = format!("{app}: connected (version {version}, source: stored)\n");
        assert_eq!(run(&["test", app]).ok(), want);
    }
}

/// Plex calls its key a token.
#[test]
fn plex_takes_a_token() {
    let setup = Setup::new();
    let plex = Plex::new(&["/hot"]);
    let url = &*plex.server.url;
    let set = ["connections", "set", "plex", "--url", url];
    setup
        .run(&[&set[..], &["--token", password()]].concat())
        .ok();
    let want = "plex: connected (version 1.43.6.11212, source: stored)\n";
    assert_eq!(setup.run(&["connections", "test", "plex"]).ok(), want);
}

#[test]
fn keys_are_masked() {
    let keys = [
        ("", "(none)"),
        ("abc", "***"),
        ("abcd", "****"),
        ("abcdef123456", "********3456"),
    ];
    for (key, want) in keys {
        assert_eq!(connections::mask(key), want);
    }
}

#[test]
fn serve_says_why_it_cant() {
    testing::set("COLDARR_PASSWORD", "pw");
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = taken.local_addr().unwrap().to_string();
    // Nothing needs to be set up yet, so what's wrong is what's asked for.
    let dir = tempfile::tempdir().unwrap();
    let fresh = dir
        .path()
        .join("coldarr.yaml")
        .to_str()
        .unwrap()
        .to_string();
    let serve = |args: &[&str]| run(&[&["--config", &fresh, "serve"], args].concat());
    serve(&["--listen", &taken]).fails("already in use");
    serve(&["--listen", "127.0.0.1:0", "--tls-cert-file", "cert.pem"])
        .fails("both TLS certificate and key files");
    serve(&["--trusted-reverse-proxies-cidr", "10.0.0.0/33"])
        .fails("parsing trusted reverse proxy CIDR");
    serve(&["--auth-proxy-header", "Remote-User"]).fails("or anyone could send it");
    fs::write(dir.path().join("coldarr-linkcache.json"), "{").unwrap();
    serve(&[]).fails("parsing link cache");
    fs::write(&fresh, "tiers: [unclosed").unwrap();
    serve(&[]).fails("parsing config");

    let setup = Setup::new();
    setup.break_connection_store();
    setup.run(&["serve"]).fails("reading encryption key");
}
