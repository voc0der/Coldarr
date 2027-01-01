use serde_json::json;

use super::*;
use crate::downloader::{is_not_found, turned_down};
use crate::testclients::{Deluge, Moves};
use crate::testserver::{Reply, Server};
use crate::time::Time;

fn client(url: &str, password: &str) -> Client {
    Client {
        move_check_interval: Duration::from_millis(1),
        ..Client::new(url, password)
    }
}

/// A Deluge with two torrents sharing files, and a client for it.
fn seeding() -> (tempfile::TempDir, String, Deluge, Client) {
    let dir = tempfile::tempdir().unwrap();
    let ssd = dir.path().join("ssd").to_str().unwrap().to_string();
    let deluge = Deluge::new();
    deluge.add("aa", "Album", "music", &ssd);
    deluge.add("bb", "Album", "", &ssd);
    let client = client(&deluge.server.url, "secret");
    (dir, ssd, deluge, client)
}

fn hashes(list: &[&str]) -> Vec<String> {
    list.iter().map(|h| h.to_string()).collect()
}

#[track_caller]
fn error<T: std::fmt::Debug>(result: anyhow::Result<T>, want: &str) -> anyhow::Error {
    let err = result.unwrap_err();
    assert!(format!("{err:#}").contains(want), "{err:#}");
    err
}

/// The Web UI starts out connected to no daemon. It's given its own machine's, whatever
/// others it knows.
#[test]
fn signs_in_once_and_connects_the_daemon() {
    let deluge = Deluge::new();
    for url in ["", "/", "/json"] {
        let client = client(&format!("{}{url}", deluge.server.url), "secret");
        for _ in 0..3 {
            assert_eq!(client.version().unwrap(), "2.1.1");
        }
    }
    assert_eq!(deluge.asked("auth.login").len(), 3, "once each");
    assert_eq!(deluge.asked("web.connect"), [json!(["local-id"])]);

    // With none on its own machine, the first will do.
    deluge.state().connected = false;
    deluge.state().hosts = json!([["local-id", "192.0.2.7", 58846, ""]]);
    client(&deluge.server.url, "secret").version().unwrap();
}

#[test]
fn signs_in_again_when_the_session_lapses() {
    let (_dir, _, deluge, client) = seeding();
    client.torrents().unwrap();
    deluge.state().session = 2;
    assert_eq!(client.torrents().unwrap().len(), 2);
    assert_eq!(deluge.asked("auth.login").len(), 2);

    // Tried once: if the password has changed since, that's what the caller sees.
    deluge.state().session = 3;
    deluge.state().password = "changed";
    let err = error(client.torrents(), "Deluge: it rejected the password");
    assert!(err.is::<AuthError>() && turned_down(&err));
    assert_eq!(deluge.asked("auth.login").len(), 3);
}

/// A call to a Web UI that has lost its daemon never gets an answer. The next one starts by
/// connecting it again.
#[test]
fn reconnects_a_daemon_that_was_restarted() {
    let (_dir, _, deluge, client) = seeding();
    client.torrents().unwrap();
    deluge.state().daemon = false;
    let err = error(client.torrents(), "core.get_torrents_status: ");
    assert!(!turned_down(&err), "it may have been carried out");
    error(
        client.torrents(),
        "couldn't connect to the daemon at 127.0.0.1:58846 - is it running?",
    );
    deluge.state().daemon = true;
    assert_eq!(client.torrents().unwrap().len(), 2);

    // A restarted Web UI still knows the session, but is connected to nothing.
    deluge.state().connected = false;
    assert_eq!(client.torrents().unwrap().len(), 2);

    deluge.state().connected = false;
    deluge.state().hosts = json!([]);
    let fresh = self::client(&deluge.server.url, "secret");
    error(fresh.torrents(), "its Web UI knows no daemon to connect to");
}

/// A request that never gets a usable answer is an error, never an empty list.
#[test]
fn unusable_answers_are_errors() {
    let open = |url: &str| client(url, "secret");
    error(open(&Server::unreachable()).torrents(), "auth.login: ");
    let page = Server::fixed(200, "<!doctype html><html><body>Sign in</body></html>");
    error(open(&page.url).torrents(), "web page instead of data");
    let garbled = Server::fixed(200, "{");
    error(
        open(&garbled.url).torrents(),
        "auth.login: decoding response",
    );
    let confused = Server::fixed(200, r#"{"error": {"message": "boom", "code": 4}}"#);
    error(open(&confused.url).torrents(), "Deluge: auth.login: boom");
    let broken = Server::fixed(502, "boom");
    let err = error(open(&broken.url).torrents(), "/json (auth.login)");
    assert_eq!(err.downcast_ref::<StatusError>().unwrap().code, 502);

    // An API whose shape changed underneath Coldarr.
    let changed = Server::new(|request| {
        Reply::json(&match request.json()["method"].as_str().unwrap() {
            "core.get_torrents_status" => json!({ "result": [], "error": null }),
            _ => json!({ "result": true, "error": null }),
        })
    });
    error(
        open(&changed.url).torrents(),
        "core.get_torrents_status: decoding response",
    );
}

#[test]
fn torrents_are_normalized() {
    let (_dir, ssd, deluge, client) = seeding();
    {
        let mut state = deluge.state();
        let partial = state.torrents.get_mut("bb").unwrap();
        partial["state"] = json!("Downloading");
        partial["total_remaining"] = json!(1024);
        partial["completed_time"] = json!(-1);
        partial["finished_time"] = json!(-1);
        partial["tracker"] = json!("");
        partial["ratio"] = json!(-1.0);
        partial["files"] = json!([{ "path": "one.mkv" }, { "path": "two.mkv" }]);
        // A magnet link it knows nothing about yet.
        let magnet = json!({ "state": "Downloading", "download_location": ssd });
        state.torrents.insert("CC".into(), magnet);
    }
    let torrents = client.torrents().unwrap();
    let [magnet, album, partial] = &torrents[..] else {
        panic!("{torrents:?}");
    };
    assert_eq!(album.added_on, album.completed_on);
    assert!(!album.added_on.is_zero());
    let want = Torrent {
        hash: "aa".into(),
        name: "Album".into(),
        state: State {
            activity: Activity::Seeding,
            stopped: false,
            name: "Seeding".into(),
        },
        category: "music".into(),
        save_path: ssd.clone(),
        content_path: format!("{ssd}/Album"),
        added_on: album.added_on,
        completed_on: album.completed_on,
        seeding_time: Some(Duration::from_secs(7 * 86400)),
        size: 4096,
        progress: 1.0,
        // The announce URL's passkey must never survive parsing.
        tracker_host: "tracker.example.org".into(),
        ratio: 1.5,
        ..Torrent::default()
    };
    assert_eq!(*album, want);
    assert!(album.complete());

    assert_eq!((partial.amount_left, partial.progress), (1024, 0.75));
    assert_eq!(partial.content_path, ssd, "no folder of its own");
    assert_eq!(partial.completed_on, Time::ZERO);
    assert_eq!((partial.seeding_time, partial.ratio), (None, 0.0));
    assert!(partial.labels().is_empty() && !partial.complete());

    assert_eq!(magnet.hash, "cc");
    assert!(!magnet.complete() && magnet.content_path.is_empty());
}

#[test]
fn states() {
    for (name, complete, activity) in [
        ("Moving", true, Activity::Moving),
        ("Checking", true, Activity::Checking),
        ("Allocating", false, Activity::Allocating),
        ("Error", true, Activity::Errored),
        ("Seeding", true, Activity::Seeding),
        ("Paused", true, Activity::Seeding),
        ("Queued", true, Activity::Seeding),
        ("Paused", false, Activity::Other),
        ("Queued", false, Activity::Other),
        ("Downloading", false, Activity::Other),
        ("Somersaulting", true, Activity::Other),
    ] {
        let state = state(name, "", complete);
        assert_eq!(state.activity, activity, "{name}");
        assert_eq!(state.stopped, name == "Paused", "{name}");
        assert_eq!(state.to_string(), name);
    }
    let state = state("Error", "disk full", false);
    assert_eq!(state.to_string(), "Error (disk full)");
}

#[test]
fn looks_up_named_torrents() {
    let (_dir, ssd, deluge, client) = seeding();
    assert!(client.torrents_by_hash(&[]).unwrap().is_empty());
    assert!(deluge.server.requests().is_empty(), "nothing to ask about");
    let found = client.torrents_by_hash(&hashes(&["aa", "gone"])).unwrap();
    assert_eq!(found.len(), 1);

    deluge.state().torrents.get_mut("aa").unwrap()["trackers"] = json!([
        { "url": "udp://Tracker.Example.org:1337/announce" },
        { "url": "https://tracker.example.org/announce?passkey=SECRET" },
        { "url": "http://backup.example.net/announce" },
    ]);
    let hosts = client.tracker_hosts("aa").unwrap();
    assert_eq!(hosts, ["tracker.example.org", "backup.example.net"]);
    let err = client.tracker_hosts("gone").unwrap_err();
    assert!(is_not_found(&err), "{err:#}");
    assert_eq!(err.to_string(), "Deluge: torrent not found");

    let occupied = client.occupied_paths().unwrap();
    let at = |name: &str| format!("{ssd}/{name}");
    let want = [".aa.parts", ".bb.parts"].map(at);
    assert_eq!(
        occupied,
        [at("Album"), want[0].clone(), at("Album"), want[1].clone()]
    );
}

#[test]
fn labels_come_from_the_label_plugin() {
    let (_dir, _, deluge, client) = seeding();
    deluge.state().labels = Some(vec!["music".into()]);
    let both = hashes(&["aa", "bb"]);
    client.set_label(&both, "seed").unwrap();
    client.set_label(&both[..1], "music").unwrap();
    assert_eq!(deluge.asked("label.add"), [json!(["seed"])], "only if new");
    let labels = client.torrents().unwrap().into_iter().map(|t| t.category);
    assert_eq!(labels.collect::<Vec<_>>(), ["music", "seed"]);
    let label = |name: &str| Label {
        name: name.into(),
        kind: LabelKind::Label,
    };
    assert_eq!(client.labels().unwrap(), [label("music"), label("seed")]);

    // What the daemon says went wrong is buried in a traceback.
    let err = error(client.set_label(&both, "a,b"), "");
    assert_eq!(
        format!("{err:#}"),
        "creating the \"a,b\" label: Deluge: label.add: Invalid label, valid characters:[a-z0-9_-]"
    );
    // It keeps labels in lower case, so this one isn't what it's then asked for.
    let err = error(client.set_label(&both, "Upper"), "");
    assert_eq!(
        format!("{err:#}"),
        "Deluge: label.set_torrent: Unknown Label"
    );

    // Turned off, Coldarr would find nothing it may touch - so the connection test says so.
    deluge.state().labels = None;
    let off = "its Label plugin is off";
    error(client.version(), off);
    error(client.labels(), off);
    error(
        client.set_label(&both, "seed"),
        "reading Deluge's labels: Deluge: its Label",
    );
    assert!(
        client
            .torrents()
            .unwrap()
            .iter()
            .all(|t| t.category.is_empty())
    );
}

#[test]
fn an_older_deluge_is_refused() {
    let old = Server::new(|request| match request.json()["method"].as_str().unwrap() {
        "daemon.get_version" => Reply::ok(r#"{"error": {"message": "Unknown method", "code": 2}}"#),
        _ => Reply::ok(r#"{"result": true}"#),
    });
    error(
        client(&old.url, "secret").version(),
        "it has no daemon.get_version - Coldarr needs Deluge 2 or later",
    );
}

#[test]
fn moves_are_seen_to_start() {
    let (dir, ssd, deluge, client) = seeding();
    let seed = dir.path().join("seed").to_str().unwrap().to_string();
    let both = hashes(&["aa", "bb"]);

    // Deluge answers the same whether or not it can.
    deluge.state().moves = Moves::NeverStart;
    let err = error(client.set_location(&both, &seed), "check that it can write");
    assert!(turned_down(&err));
    let found = deluge.asked("core.get_torrents_status").len();
    assert_eq!(found, MOVE_CHECKS, "it's given a while");

    deluge.state().moves = Moves::Drag;
    client.set_location(&both, &seed).unwrap();
    assert!(client.torrents().unwrap()[0].state.in_flight());

    deluge.state().moves = Moves::Fail;
    error(
        client.set_location(&both, &seed),
        "Error (Failed to move download folder: disk full)",
    );

    deluge.state().moves = Moves::Land;
    client.set_location(&both, &seed).unwrap();
    let moved = client.torrents().unwrap();
    assert!(moved.iter().all(|t| t.save_path == seed));
    assert!(!std::fs::exists(format!("{ssd}/Album")).unwrap());

    let err = client.set_location(&hashes(&["gone"]), &seed).unwrap_err();
    assert_eq!(err.to_string(), "Deluge: core.move_storage: 'gone'");

    // Accepted, it isn't a failure that it can't be checked on.
    let deaf = Server::new(|request| match request.json()["method"].as_str().unwrap() {
        "core.get_torrents_status" => Reply::status(502, ""),
        "core.move_storage" => Reply::ok(r#"{"result": null}"#),
        _ => Reply::ok(r#"{"result": true}"#),
    });
    let client = self::client(&deaf.url, "secret");
    client.set_location(&both, &seed).unwrap();
}

#[test]
fn removes_torrents() {
    let (_dir, ssd, deluge, client) = seeding();
    client.delete(&hashes(&["aa"]), false).unwrap();
    assert!(std::fs::exists(format!("{ssd}/Album")).unwrap());
    // One it no longer has is as good as removed.
    client.delete(&hashes(&["aa", "bb"]), true).unwrap();
    assert!(!std::fs::exists(format!("{ssd}/Album")).unwrap());
    assert!(client.torrents().unwrap().is_empty());
    let want = [json!([["aa"], false]), json!([["aa", "bb"], true])];
    assert_eq!(deluge.asked("core.remove_torrents"), want);
}
