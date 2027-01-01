use serde_json::json;

use super::*;
use crate::downloader::{is_not_found, turned_down};
use crate::testclients::{Moves, Transmission, password};
use crate::testserver::{Reply, Server};
use crate::time::Time;

/// Without a username there's no login, and the password is never sent.
fn open(url: &str) -> Client {
    Client::new(url, "", password())
}

/// A Transmission with two torrents sharing files, and a client for it.
fn seeding() -> (tempfile::TempDir, String, Transmission, Client) {
    let dir = tempfile::tempdir().unwrap();
    let ssd = dir.path().join("ssd").to_str().unwrap().to_string();
    let transmission = Transmission::new();
    transmission.add("aa", "Album", &["music", "flac"], &ssd);
    transmission.add("bb", "Album", &[], &ssd);
    let client = open(&transmission.server.url);
    (dir, ssd, transmission, client)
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

#[test]
fn any_of_its_addresses_will_do() {
    for url in [
        "http://t:9091",
        "http://t:9091/",
        "http://t:9091/transmission/",
        "http://t:9091/transmission/web/",
        "http://t:9091/transmission/rpc",
    ] {
        assert_eq!(rpc_url(url), "http://t:9091/transmission/rpc", "{url}");
    }
    let behind_a_proxy = "https://example.org/torrents/rpc";
    assert_eq!(rpc_url(behind_a_proxy), behind_a_proxy);
}

#[test]
fn repeats_the_session_id_it_is_given() {
    let (_dir, _, transmission, client) = seeding();
    for _ in 0..3 {
        assert_eq!(client.version().unwrap(), "4.0.6");
    }
    assert_eq!(transmission.server.requests().len(), 4, "refused once");
    transmission.state().session_id = "second";
    assert_eq!(client.torrents().unwrap().len(), 2);

    // One that's never satisfied isn't asked forever.
    let fussy = Server::fixed(409, "");
    let err = error(
        open(&fussy.url).version(),
        "/transmission/rpc (session-get)",
    );
    assert_eq!(err.downcast_ref::<StatusError>().unwrap().code, 409);
    assert_eq!(fussy.requests().len(), 2);
}

#[test]
fn says_why_it_was_not_let_in() {
    let (_dir, _, transmission, client) = seeding();
    transmission.state().login = http::basic_auth(b"admin", password().as_bytes());
    let url = &transmission.server.url;
    Client::new(url, "admin", password()).version().unwrap();
    let err = error(
        Client::new(url, "admin", &password()[1..]).version(),
        "Transmission: it rejected the username or password",
    );
    assert!(err.is::<AuthError>() && turned_down(&err));
    error(client.version(), "it needs a login");

    for (status, want) in [(403, "rpc-whitelist"), (421, "rpc-host-whitelist")] {
        let server = Server::fixed(status, "<h1>no</h1>");
        error(open(&server.url).version(), want);
    }
}

/// A request that never gets a usable answer is an error, never an empty list.
#[test]
fn unusable_answers_are_errors() {
    error(open(&Server::unreachable()).torrents(), "torrent-get: ");
    let page = Server::fixed(200, "<!doctype html><html><body>Sign in</body></html>");
    error(open(&page.url).torrents(), "web page instead of data");
    for garbled in [
        "{",
        r#"{"result": "success"}"#,
        r#"{"result": "success", "arguments": {}}"#,
    ] {
        let server = Server::fixed(200, garbled);
        error(
            open(&server.url).torrents(),
            "torrent-get: decoding response",
        );
    }
    let refuses = Server::fixed(200, r#"{"result": "no such method"}"#);
    let err = error(open(&refuses.url).torrents(), "");
    assert_eq!(
        err.to_string(),
        "Transmission: torrent-get: no such method",
        "its own words"
    );
    assert!(turned_down(&err));
}

#[test]
fn labels_need_version_3() {
    let (_dir, _, transmission, client) = seeding();
    transmission.state().session = json!({ "version": "2.94 (d8e60ee44f)", "rpc-version": 15 });
    error(
        client.version(),
        "need Transmission 3.00 or later, and this is 2.94",
    );
}

#[test]
fn torrents_are_normalized() {
    let (_dir, ssd, transmission, client) = seeding();
    {
        let mut state = transmission.state();
        let partial = &mut state.torrents[1];
        partial["hashString"] = json!("BB");
        partial["status"] = json!(4);
        partial["leftUntilDone"] = json!(1024);
        partial["percentDone"] = json!(0.75);
        partial["doneDate"] = json!(0);
        partial["uploadRatio"] = json!(-1);
        partial["trackers"] = json!([]);
        partial["files"] = json!([{ "name": "one.mkv" }, { "name": "two.mkv" }]);
        // A magnet link it knows nothing about yet has nothing left to fetch, either.
        state.torrents.push(json!({
            "hashString": "cc", "status": 4, "percentDone": 1, "downloadDir": ssd,
            "secondsSeeding": null,
        }));
    }
    let torrents = client.torrents().unwrap();
    let [album, partial, magnet] = &torrents[..] else {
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
            name: "seeding".into(),
        },
        tags: vec!["music".into(), "flac".into()],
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

    assert_eq!(partial.hash, "bb");
    assert_eq!((partial.amount_left, partial.progress), (1024, 0.75));
    assert_eq!(partial.content_path, ssd, "no folder of its own");
    assert_eq!((partial.completed_on, partial.ratio), (Time::ZERO, 0.0));
    assert!(partial.tracker_host.is_empty() && !partial.complete());

    assert!(!magnet.complete() && magnet.content_path.is_empty());
    assert_eq!(magnet.seeding_time, None);
}

#[test]
fn states() {
    for (status, complete, activity, name) in [
        (0, true, Activity::Seeding, "stopped"),
        (0, false, Activity::Other, "stopped"),
        (1, true, Activity::Checking, "verifying"),
        (2, true, Activity::Checking, "verifying"),
        (3, false, Activity::Other, "queued to download"),
        (4, false, Activity::Other, "downloading"),
        (5, true, Activity::Seeding, "queued to seed"),
        (6, true, Activity::Seeding, "seeding"),
        (7, true, Activity::Other, "status 7"),
    ] {
        // A tracker's error keeps a torrent from nothing.
        let state = state(status, 2, "Unregistered torrent", complete);
        assert_eq!(state.activity, activity, "{name}");
        assert_eq!(state.stopped, status == 0, "{name}");
        assert_eq!(state.to_string(), name);
    }
    for (message, want) in [
        ("No data found!", "an error (No data found!)"),
        ("", "an error"),
    ] {
        let state = state(0, LOCAL_ERROR, message, true);
        assert!(state.errored() && state.to_string() == want, "{state}");
    }
}

/// Unfinished torrents can be kept in a folder of their own until they're done.
#[test]
fn unfinished_torrents_may_be_elsewhere() {
    let (_dir, ssd, transmission, client) = seeding();
    let content = || {
        let torrents = client.torrents().unwrap().into_iter();
        let content: Vec<_> = torrents.map(|t| t.content_path).collect();
        content
    };
    let album = format!("{ssd}/Album");
    transmission.state().session["incomplete-dir-enabled"] = json!(true);
    assert_eq!(content(), [&*album, &album]);
    assert!(transmission.asked("session-get").is_empty(), "all are done");

    transmission.state().torrents[1]["leftUntilDone"] = json!(1024);
    assert_eq!(content(), [&*album, "/incomplete/Album"]);
    // It doesn't say which of the two it's in, nor how its files are named until they're done.
    let part = format!("{ssd}/Album.part");
    let want = [
        &*album,
        &album,
        &album,
        &part,
        "/incomplete/Album",
        "/incomplete/Album.part",
    ];
    assert_eq!(client.occupied_paths().unwrap(), want);

    transmission.state().session["incomplete-dir-enabled"] = json!(false);
    assert_eq!(content(), [&*album, &album]);
}

#[test]
fn looks_up_named_torrents() {
    let (_dir, _, transmission, client) = seeding();
    assert!(client.torrents_by_hash(&[]).unwrap().is_empty());
    assert!(
        transmission.server.requests().is_empty(),
        "nothing to ask about"
    );
    let found = client.torrents_by_hash(&hashes(&["aa", "gone"])).unwrap();
    assert_eq!(found.len(), 1);

    transmission.state().torrents[0]["trackers"] = json!([
        { "announce": "udp://Tracker.Example.org:1337/announce" },
        { "announce": "https://tracker.example.org/announce?passkey=SECRET" },
        { "announce": "http://backup.example.net/announce" },
    ]);
    let hosts = client.tracker_hosts("aa").unwrap();
    assert_eq!(hosts, ["tracker.example.org", "backup.example.net"]);
    let err = client.tracker_hosts("gone").unwrap_err();
    assert!(is_not_found(&err), "{err:#}");
}

/// A torrent keeps the labels it has: Radarr may be going by one of them.
#[test]
fn a_label_joins_the_others() {
    let (_dir, _, transmission, client) = seeding();
    let both = hashes(&["aa", "bb"]);
    client.set_label(&both, "seed").unwrap();
    client.set_label(&both, "seed").unwrap();
    let want = [
        json!({ "ids": ["aa"], "labels": ["music", "flac", "seed"] }),
        json!({ "ids": ["bb"], "labels": ["seed"] }),
    ];
    assert_eq!(transmission.asked("torrent-set"), want, "only if new");
    let label = |name: &str| Label {
        name: name.into(),
        kind: LabelKind::Label,
    };
    let want = ["flac", "music", "seed"].map(label);
    assert_eq!(client.labels().unwrap(), want, "each once");

    error(client.set_label(&both, "a,b"), "cannot contain comma");
    let unreachable = open(&Server::unreachable());
    let reading = "reading Transmission's labels: ";
    error(unreachable.set_label(&both, "seed"), reading);
}

#[test]
fn a_move_is_over_once_it_answers() {
    let (dir, ssd, transmission, client) = seeding();
    let seed = dir.path().join("seed").to_str().unwrap().to_string();
    let both = hashes(&["aa", "bb"]);

    // Version 3.00 answers the same whether or not it could.
    transmission.state().moves = Moves::NeverStart;
    let err = error(client.set_location(&both, &seed), "check that it can write");
    assert!(turned_down(&err));
    transmission.state().moves = Moves::Fail;
    error(
        client.set_location(&both, &seed),
        "it reports an error (Permission denied (13))",
    );

    transmission.state().moves = Moves::Land;
    client.set_location(&both, &seed).unwrap();
    assert_eq!(transmission.torrent("bb")["downloadDir"], json!(seed));
    assert!(!std::fs::exists(format!("{ssd}/Album")).unwrap());
    assert!(!client.shows_moves());

    // Accepted, it isn't a failure that it can't be checked on.
    let deaf = Server::new(|request| match request.json()["method"].as_str().unwrap() {
        "torrent-get" => Reply::status(500, ""),
        _ => Reply::ok(r#"{"result": "success", "arguments": {}}"#),
    });
    let client = open(&deaf.url);
    client.set_location(&both, &seed).unwrap();
}

/// A move to another disk can take hours, all of them without an answer.
#[test]
fn no_answer_in_time_means_it_is_still_moving() {
    let (gave_up, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let busy = Server::new(move |_| {
        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
        Reply::ok(r#"{"result": "success"}"#)
    });
    let client = Client {
        http: http::Client::new(Duration::from_millis(50)),
        ..open(&busy.url)
    };
    client.set_location(&hashes(&["aa"]), "/seed").unwrap();
    error(client.torrents(), "timed out");
    drop(gave_up);

    // Any other lost answer is for the caller to worry about.
    let unreachable = open(&Server::unreachable());
    let err = unreachable
        .set_location(&hashes(&["aa"]), "/seed")
        .unwrap_err();
    assert!(!turned_down(&err));
}

#[test]
fn removes_torrents() {
    let (_dir, ssd, transmission, client) = seeding();
    client.delete(&hashes(&["aa"]), false).unwrap();
    assert!(std::fs::exists(format!("{ssd}/Album")).unwrap());
    client.delete(&hashes(&["aa", "bb"]), true).unwrap();
    assert!(!std::fs::exists(format!("{ssd}/Album")).unwrap());
    assert!(client.torrents().unwrap().is_empty());
    assert!(transmission.torrent("bb").is_null());
    client.disable_auto_management(&hashes(&["aa"])).unwrap();
}
