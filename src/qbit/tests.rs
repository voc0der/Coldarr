use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::downloader::Activity;
use crate::testserver::{Reply, Request, Server};
use crate::time::Time;

/// The slice of qBittorrent's WebUI API the client uses, with a real login: a
/// cookie session named the way qBittorrent 5.2+ names it, an optional API key,
/// and the "Fails." answer a wrong password gets.
struct FakeQbit {
    server: Server,
    state: Arc<Mutex<State>>,
}

struct State {
    password: &'static str,
    /// Empty when the server predates API keys and ignores them.
    api_key: &'static str,
    /// The WebUI skips authentication for this client.
    no_auth: bool,
    banned: bool,
    sessions: HashSet<String>,
    torrents: &'static str,
}

impl FakeQbit {
    fn new() -> FakeQbit {
        let state = Arc::new(Mutex::new(State {
            password: "secret",
            api_key: "",
            no_auth: false,
            banned: false,
            sessions: HashSet::new(),
            torrents: "[]",
        }));
        let shared = state.clone();
        let server = Server::new(move |r| serve(&mut shared.lock().unwrap(), r));
        FakeQbit { server, state }
    }

    /// One that skips authentication.
    fn open(torrents: &'static str) -> FakeQbit {
        let fake = FakeQbit::new();
        fake.with(|s| {
            s.no_auth = true;
            s.torrents = torrents;
        });
        fake
    }

    fn with(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state.lock().unwrap());
    }

    fn client(&self, api_key: &str, username: &str, password: &str) -> Client {
        client(&self.server.url, api_key, username, password)
    }

    fn logins(&self) -> usize {
        self.server.requests_to(LOGIN_PATH).len()
    }
}

fn client(url: &str, api_key: &str, username: &str, password: &str) -> Client {
    Client::new(
        url,
        Auth {
            api_key: api_key.into(),
            username: username.into(),
            password: password.into(),
        },
    )
}

fn serve(s: &mut State, r: &Request) -> Reply {
    if r.path == LOGIN_PATH {
        if s.banned {
            return Reply::status(403, "Your IP address has been banned.");
        }
        if r.form("username") != "admin" || r.form("password") != s.password {
            return Reply::ok("Fails.");
        }
        let id = format!("session-{}", s.sessions.len() + 1);
        let cookie = format!("QBT_SID_8080={id}; Path=/; HttpOnly; SameSite=Strict");
        s.sessions.insert(id);
        return Reply::ok("Ok.").with_header("Set-Cookie", &cookie);
    }

    let key = r.header("x-api-key");
    let authorized = if s.no_auth {
        true
    } else if !key.is_empty() && !s.api_key.is_empty() {
        key == s.api_key
    } else {
        r.header("cookie")
            .strip_prefix("QBT_SID_8080=")
            .is_some_and(|id| s.sessions.contains(id))
    };
    if !authorized {
        return Reply::status(403, "Forbidden");
    }

    match (r.path.as_str(), r.query("hash").as_str()) {
        ("/api/v2/app/version", _) => Reply::ok("v5.2.3\n"),
        ("/api/v2/torrents/info", _) => Reply::ok(s.torrents),
        ("/api/v2/torrents/categories", _) => Reply::ok(
            r#"{"movies": {"name": "movies", "savePath": "/downloads/movies"},
                "seed": {"name": "seed", "savePath": ""}}"#,
        ),
        ("/api/v2/torrents/tags", _) => Reply::ok(r#"["transfer", "prowlarr"]"#),
        ("/api/v2/torrents/files", "loose") => {
            Reply::ok(r#"[{"name": "a.mkv"}, {"name": "extras/b.srt"}, {"name": ""}]"#)
        }
        ("/api/v2/torrents/trackers", "abc") => Reply::ok(
            r#"[
                {"url": "** [DHT] **", "status": 0, "tier": -1},
                {"url": "https://tracker.example.org/announce?passkey=SECRET", "tier": 0},
                {"url": "udp://Tracker.Example.org:1337/announce", "tier": 1},
                {"url": "http://backup.example.net/announce", "tier": 2},
                {"url": "not a url", "tier": 3}
            ]"#,
        ),
        ("/api/v2/torrents/setCategory", _) if r.form("category") == "missing" => {
            Reply::status(409, "Incorrect category name")
        }
        _ if r.method == "POST" => Reply::ok(""),
        _ => Reply::not_found(),
    }
}

fn hashes(list: &[&str]) -> Vec<String> {
    list.iter().map(|h| h.to_string()).collect()
}

fn error<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
    format!("{:#}", result.unwrap_err())
}

#[test]
fn logs_in_once_and_reuses_the_session() {
    let fake = FakeQbit::new();
    let c = client(&format!("{}/", fake.server.url), "", "admin", "secret");
    for _ in 0..3 {
        assert_eq!(c.version().unwrap(), "v5.2.3");
    }
    assert_eq!(fake.logins(), 1);
}

/// qBittorrent forgets sessions on restart and after its session timeout; the
/// client signs in once more rather than failing the request.
#[test]
fn signs_in_again_when_the_session_lapses() {
    let fake = FakeQbit::new();
    let c = fake.client("", "admin", "secret");
    c.version().unwrap();
    fake.with(|s| s.sessions.clear());
    c.version().unwrap();
    assert_eq!(fake.logins(), 2);

    // Tried once: if the password has changed since, that's what the caller sees.
    fake.with(|s| {
        s.sessions.clear();
        s.password = "changed";
    });
    let e = c.version().unwrap_err();
    assert!(e.is::<AuthError>() && e.to_string().contains("rejected the username or password"));
    assert_eq!(fake.logins(), 3);
}

#[test]
fn auth_failures_are_clear_and_never_retried() {
    let fake = FakeQbit::new();
    let e = fake.client("", "admin", "wrong").version().unwrap_err();
    assert!(e.is::<AuthError>() && e.to_string().contains("rejected the username or password"));
    // Repeating a rejected login is how addresses get banned.
    assert_eq!(fake.logins(), 1);

    let e = fake.client("", "", "").version().unwrap_err();
    assert!(e.is::<AuthError>() && e.to_string().contains("needs a login"));

    fake.with(|s| s.banned = true);
    let e = fake.client("", "admin", "secret").version().unwrap_err();
    assert!(
        e.is::<AuthError>()
            && e.to_string()
                .ends_with("failed logins: Your IP address has been banned.")
    );
}

/// A proxy can strip the body off a 403, which must not leave a dangling ": ".
#[test]
fn banned_without_an_explanation() {
    let server = Server::fixed(403, "");
    let e = error(client(&server.url, "", "admin", "secret").version());
    assert!(e.ends_with("too many failed logins"), "{e}");
}

#[test]
fn api_keys() {
    let fake = FakeQbit::new();
    fake.with(|s| s.api_key = "key-123");
    fake.client("key-123", "", "").version().unwrap();
    assert_eq!(fake.logins(), 0);

    let e = error(fake.client("wrong", "", "").version());
    assert!(e.contains("did not accept the API key"));

    // A key qBittorrent turns down falls back to the username and password, and
    // later requests skip the key entirely.
    let c = fake.client("wrong", "admin", "secret");
    c.version().unwrap();
    c.version().unwrap();
    assert_eq!(fake.logins(), 1);
    assert_eq!(
        fake.server.requests().pop().unwrap().header("x-api-key"),
        ""
    );
}

#[test]
fn no_login_is_needed_when_the_web_ui_skips_it() {
    FakeQbit::open("[]").client("", "", "").version().unwrap();
}

/// A request that never gets a usable answer is an error, never an empty list -
/// "qBittorrent has no downloads" would make every file it seeds look orphaned.
#[test]
fn unusable_answers_are_errors() {
    let open = |url: &str| client(url, "", "", "");
    assert!(open(&Server::unreachable()).torrents().is_err());
    assert!(error(open("http://qbit host:8080").torrents()).contains("building request"));
    let e = error(client(&Server::unreachable(), "", "admin", "secret").version());
    assert!(e.contains(LOGIN_PATH), "{e}");

    // A login page in front of qBittorrent (an auth proxy) answering 200.
    let page = Server::fixed(200, "<!doctype html><html><body>Sign in</body></html>");
    assert!(error(open(&page.url).torrents()).contains("web page instead of data"));
    assert!(error(open(&page.url).version()).contains("web page instead of a version"));

    // An API whose shape changed underneath Coldarr.
    let changed = Server::fixed(200, r#"{"torrents": []}"#);
    assert!(error(open(&changed.url).torrents()).contains("decoding response"));
    let tags = FakeQbit::open(r#"[{"hash": "abc", "tags": 5}]"#);
    assert!(error(open(&tags.server.url).torrents()).contains("decoding response"));

    let cut_short = Server::new(|_| Reply {
        cut_short: 1000,
        ..Reply::ok("[]")
    });
    assert!(error(open(&cut_short.url).torrents()).contains("reading response"));

    // Server errors keep their status.
    let broken = Server::fixed(500, "boom");
    let code = |e: anyhow::Error| e.downcast_ref::<StatusError>().map(|e| e.code);
    let c = open(&broken.url);
    assert_eq!(
        code(c.set_location(&hashes(&["a"]), "/seed").unwrap_err()),
        Some(500)
    );
    assert!(c.labels().is_err());
    let c = client(&broken.url, "", "u", "p");
    assert_eq!(code(c.version().unwrap_err()), Some(500));
}

#[test]
fn a_connection_lost_after_signing_in_again_is_an_error() {
    let asked = AtomicUsize::new(0);
    let server = Server::new(move |r| match r.path.as_str() {
        LOGIN_PATH => Reply::ok("Ok."),
        _ if asked.fetch_add(1, Ordering::SeqCst) == 0 => Reply::status(403, "Forbidden"),
        _ => Reply {
            cut_short: 10,
            ..Reply::ok("v5")
        },
    });
    let e = error(client(&server.url, "", "admin", "secret").version());
    assert!(e.starts_with("GET /api/v2/app/version: "), "{e}");
}

#[test]
fn torrents_are_normalized() {
    let fake = FakeQbit::open(
        r#"[
            {"hash": "ABCDEF", "name": "Movie.2020", "state": "stalledUP", "category": "movies",
             "tags": "seed, transfer ,", "save_path": "/downloads",
             "content_path": "/downloads/Movie.2020", "added_on": 1700000000,
             "completion_on": 1700003600, "seeding_time": 7200, "amount_left": 0, "size": 1000,
             "progress": 1, "auto_tmm": false, "ratio": 1.5,
             "tracker": "https://Tracker.Example.org:443/announce/PASSKEY123"},
            {"hash": "123", "name": "Downloading", "state": "downloading", "tags": ["a", " b "],
             "completion_on": 4294967295, "progress": 0.4, "amount_left": 600, "tracker": ""},
            {"hash": "456", "state": "pausedUP", "tags": "", "completion_on": -1}
        ]"#,
    );
    let torrents = fake.client("", "", "").torrents().unwrap();
    let [seeding, downloading, old] = &torrents[..] else {
        panic!("{torrents:?}");
    };
    assert_eq!(
        *seeding,
        Torrent {
            hash: "abcdef".into(),
            name: "Movie.2020".into(),
            state: state("stalledUP"),
            category: "movies".into(),
            tags: vec!["seed".into(), "transfer".into()],
            save_path: "/downloads".into(),
            content_path: "/downloads/Movie.2020".into(),
            added_on: Time::from_unix(1_700_000_000).unwrap(),
            completed_on: Time::from_unix(1_700_003_600).unwrap(),
            seeding_time: Some(Duration::from_secs(7200)),
            size: 1000,
            progress: 1.0,
            // The announce URL's passkey must never survive parsing.
            tracker_host: "tracker.example.org".into(),
            ratio: 1.5,
            ..Torrent::default()
        }
    );
    assert!(seeding.complete());
    assert_eq!(seeding.labels(), ["movies", "seed", "transfer"]);
    assert!(downloading.completed_on.is_zero() && !downloading.complete());
    assert_eq!(downloading.labels(), ["a", "b"]);
    assert_eq!(old.seeding_time, None);
    assert!(old.tags.is_empty() && old.completed_on.is_zero());
}

#[test]
fn torrents_by_hash() {
    let fake = FakeQbit::open("[]");
    let c = fake.client("", "", "");
    assert!(c.torrents_by_hash(&[]).unwrap().is_empty());
    assert!(fake.server.requests().is_empty(), "nothing to ask about");
    c.torrents_by_hash(&hashes(&["a", "b"])).unwrap();
    assert_eq!(fake.server.requests()[0].query("hashes"), "a|b");
}

#[test]
fn labels_trackers_and_files() {
    let fake = FakeQbit::open("[]");
    let c = fake.client("", "", "");
    let label = |name: &str, kind| Label {
        name: name.into(),
        kind,
    };
    let want = [
        label("movies", LabelKind::Category),
        label("seed", LabelKind::Category),
        label("transfer", LabelKind::Tag),
        label("prowlarr", LabelKind::Tag),
    ];
    assert_eq!(c.labels().unwrap(), want);

    let hosts = c.tracker_hosts("abc").unwrap();
    assert_eq!(hosts, ["tracker.example.org", "backup.example.net"]);
    assert_eq!(
        c.file_names("loose").unwrap(),
        ["a.mkv", "extras/b.srt", ""]
    );
    let err = c.tracker_hosts("gone").unwrap_err();
    assert!(is_not_found(&err));
    assert!(format!("{err:#}").ends_with(": qBittorrent: torrent not found"));
    assert!(is_not_found(&c.file_names("gone").unwrap_err()));
    assert!(!is_not_found(&anyhow!("something else")));
}

#[test]
fn writes() {
    let fake = FakeQbit::new();
    let c = fake.client("", "admin", "secret");
    let (one, two) = (hashes(&["a"]), hashes(&["a", "b"]));
    c.set_location(&two, "/seed/movies").unwrap();
    c.set_label(&one, "seed").unwrap();
    c.disable_auto_management(&one).unwrap();
    c.delete(&two, true).unwrap();
    let e = c.set_label(&one, "missing").unwrap_err();
    assert_eq!(e.downcast_ref::<StatusError>().unwrap().code, 409);

    let sent = fake.server.requests().into_iter().skip(1);
    let sent: Vec<_> = sent
        .filter(|r| r.method == "POST")
        .map(|r| (r.path.replace("/api/v2/torrents/", ""), r.text()))
        .collect();
    let post = |path: &str, form: &str| (path.to_string(), form.to_string());
    assert_eq!(
        sent,
        [
            post("setLocation", "hashes=a%7Cb&location=%2Fseed%2Fmovies"),
            post("setCategory", "hashes=a&category=seed"),
            post("setAutoManagement", "hashes=a&enable=false"),
            post("delete", "hashes=a%7Cb&deleteFiles=true"),
            // One it doesn't have is created first, with no save path of its own.
            post("createCategory", "category=missing&savePath="),
            post("setCategory", "hashes=a&category=missing"),
        ]
    );
}

#[test]
fn states() {
    for (name, activity) in [
        ("moving", Activity::Moving),
        ("checkingUP", Activity::Checking),
        ("checkingDL", Activity::Checking),
        ("checkingResumeData", Activity::Checking),
        ("allocating", Activity::Allocating),
        ("uploading", Activity::Seeding),
        ("stalledUP", Activity::Seeding),
        ("queuedUP", Activity::Seeding),
        ("forcedUP", Activity::Seeding),
        ("pausedUP", Activity::Seeding),
        ("stoppedUP", Activity::Seeding),
        ("error", Activity::Errored),
        ("missingFiles", Activity::Errored),
        ("downloading", Activity::Other),
        ("somethingNew", Activity::Other),
    ] {
        let got = state(name);
        assert_eq!(got.activity, activity, "{name}");
        assert_eq!(got.to_string(), name);
        let stopped = matches!(name, "pausedUP" | "stoppedUP");
        assert_eq!(got.stopped, stopped, "{name}");
        let busy = ["moving", "checking", "allocating"];
        let in_flight = busy.iter().any(|busy| name.starts_with(busy));
        assert_eq!(got.in_flight(), in_flight, "{name}");
    }
    assert!(state("stoppedDL").stopped && state("pausedDL").stopped);
}
