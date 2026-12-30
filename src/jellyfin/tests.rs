use std::sync::atomic::{AtomicUsize, Ordering};

use super::moved::{MAX_RESOLVE_POLL_INTERVAL, resolve_backoff_ceiling};
use super::*;
use crate::logging::capture;
use crate::testserver::{Reply, Request, Server};

/// Polls fast enough that a retry test finishes in milliseconds.
fn client(server: &Server) -> Client {
    Client {
        resolve_poll_interval: Duration::from_millis(1),
        resolve_timeout: Duration::from_secs(10),
        ..Client::new(&server.url, "key")
    }
}

fn error<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
    format!("{:#}", result.unwrap_err())
}

fn moved(title: &str, new_path: &str) -> MovedItem {
    MovedItem {
        title: title.into(),
        old_path: String::new(),
        new_path: new_path.into(),
    }
}

/// The writes a server received, as "METHOD path".
fn writes(server: &Server) -> Vec<String> {
    server
        .requests()
        .iter()
        .filter(|r| r.method != "GET")
        .map(|r| format!("{} {}", r.method, r.path))
        .collect()
}

/// A server with one user, whose library listing `items` answers.
fn one_user(items: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Server {
    Server::new(move |r| match (r.method.as_str(), r.path.as_str()) {
        (_, "/Users") => Reply::ok(r#"[{"Id": "u1"}]"#),
        ("GET", _) => items(r),
        _ => Reply::status(204, ""),
    })
}

/// Getting the scheme wrong locks Coldarr out of every Jellyfin 12 server, and no
/// other test would notice: the servers here never check credentials.
#[test]
fn reads_and_writes_are_authorized() {
    let server = Server::fixed(
        200,
        r#"{"Version": "10.9.0", "ServerName": "home", "Id": "abc"}"#,
    );
    let c = Client::new(&format!("{}/", server.url), "key");
    assert_eq!(c.ping().unwrap(), ("10.9.0".into(), "home".into()));
    assert_eq!(c.server_id().unwrap(), "abc");
    c.refresh_library().unwrap();
    let requests = server.requests();
    assert_eq!(requests[0].path, "/System/Info");
    assert_eq!(
        (requests[2].method.as_str(), requests[2].path.as_str()),
        ("POST", "/Library/Refresh")
    );
    for r in requests {
        assert_eq!(
            r.header("authorization"),
            format!(
                "MediaBrowser Client=\"Coldarr\", Device=\"Coldarr\", DeviceId=\"coldarr\", \
                 Version=\"{}\", Token=\"key\"",
                env!("COLDARR_VERSION")
            )
        );
    }
}

#[test]
fn starts_a_scheduled_task_by_its_key() {
    let tasks = |state: &str| {
        let tasks = format!(
            r#"[{{"Id": "other", "Key": "RefreshLibrary", "State": "Idle"}},
                {{"Id": "runtime-id", "Key": "UserDataRestore", "State": "{state}"}}]"#
        );
        Server::new(move |r| match r.method.as_str() {
            "GET" => Reply::ok(tasks.clone()),
            _ => Reply::status(204, ""),
        })
    };
    let idle = tasks("Idle");
    client(&idle)
        .start_scheduled_task(USER_DATA_RESTORE_TASK_KEY)
        .unwrap();
    assert_eq!(writes(&idle), ["POST /ScheduledTasks/Running/runtime-id"]);

    let running = tasks("Running");
    client(&running)
        .start_scheduled_task(USER_DATA_RESTORE_TASK_KEY)
        .unwrap();
    assert!(writes(&running).is_empty(), "it needs no second start");
}

#[test]
fn scheduled_task_failures() {
    let start = |tasks: &'static str| {
        let server = Server::new(move |r| match r.method.as_str() {
            "GET" if !tasks.is_empty() => Reply::ok(tasks),
            "GET" => Reply::status(500, ""),
            _ => Reply::status(403, ""),
        });
        error(client(&server).start_scheduled_task(USER_DATA_RESTORE_TASK_KEY))
    };
    assert!(start("").contains("listing scheduled tasks"));
    assert!(start(r#"{"Id": "not a list"}"#).contains("decoding response"));
    assert!(start("[]").contains("required plugin is not installed"));
    assert!(start(r#"[{"Key": "UserDataRestore"}]"#).contains("has no runtime ID"));
    let refused = start(r#"[{"Id": "rid", "Key": "UserDataRestore", "State": "Idle"}]"#);
    assert!(refused.contains("unexpected status 403"));

    let server = Server::fixed(200, "[]");
    assert!(error(client(&server).start_scheduled_task("  ")).contains("key is required"));
    assert!(server.requests().is_empty());
}

/// Jellyfin defaults both refresh modes to "None" when they're omitted, so a
/// refresh that forgets them is a no-op that still answers 204.
#[test]
fn refreshes_send_explicit_modes() {
    let server = Server::fixed(204, "");
    client(&server).refresh_item("item/1").unwrap();
    let request = server.requests().remove(0);
    assert_eq!(request.path, "/Items/item%2F1/Refresh");
    assert_eq!(
        request.raw_query,
        "metadataRefreshMode=FullRefresh&imageRefreshMode=FullRefresh&replaceAllMetadata=true&\
         replaceAllImages=true&regenerateTrickplay=false"
    );

    let gone = Server::fixed(404, "no such item");
    let err = client(&gone).refresh_item("stale").unwrap_err();
    assert!(err.is::<ItemNotFound>());
    assert!(format!("{err:#}").ends_with(": jellyfin: item not found"));
}

/// An empty item ID would refresh the wrong endpoint entirely.
#[test]
fn writes_with_nothing_to_say_are_skipped() {
    let server = Server::fixed(204, "");
    let c = client(&server);
    assert!(error(c.refresh_item("")).contains("empty item ID"));
    c.report_media_updated(["", ""], "Created").unwrap();
    let never_landed = [MovedItem {
        old_path: "/hot/A".into(),
        ..moved("A", "")
    }];
    c.report_moved(&never_landed).unwrap();
    c.resolve_and_refresh(&never_landed).unwrap();
    assert!(server.requests().is_empty());
}

#[test]
fn unusable_answers_are_errors() {
    for server in [Server::fixed(502, "down"), Server::fixed(200, r#"{"Id": "#)] {
        assert!(client(&server).ping().is_err());
        assert!(client(&server).server_id().is_err());
    }
    let cut_short = Server::new(|_| Reply {
        cut_short: 1000,
        ..Reply::ok("{}")
    });
    let c = client(&cut_short);
    assert!(error(c.ping()).contains("GET /System/Info: reading response"));
    assert!(error(c.refresh_library()).contains("POST /Library/Refresh: reading response"));

    let malformed = Client::new("http://jellyfin host:8096", "key");
    assert!(error(malformed.ping()).contains("building request"));
    assert!(error(malformed.refresh_library()).contains("building request"));

    let address = Server::unreachable();
    let gone = Client::new(&address, "key");
    assert!(error(gone.ping()).starts_with("GET /System/Info: "));
    assert!(error(gone.refresh_item("unreachable-item")).contains("unreachable-item/Refresh: "));
    // A failed write is logged: its outcome is otherwise invisible.
    assert!(capture::contains(
        "jellyfin: POST /Items/unreachable-item/Refresh?metadata"
    ));
}

/// Two users, where a movie is favorited only by the second and a series is
/// visible to both. The movie's path is the video file itself, one level inside
/// the folder Radarr reports, unlike the series' own.
#[test]
fn favorites_and_ids_are_the_union_over_users() {
    const MOVIE: &str = r#"{"Id": "movie-1", "Path": "/hot/Movie A/Movie A.mkv", "Type": "Movie"}"#;
    const SHOW: &str = r#"{"Id": "series-1", "Path": "/hot/Show A", "Type": "Series"}"#;
    // Jellyfin lists some items (virtual or not yet scanned) with no path.
    const VIRTUAL: &str = r#"{"Id": "virtual-1", "Type": "Movie"}"#;
    let server = Server::new(|r| {
        let items = match (r.path.as_str(), r.query("Filters").as_str()) {
            ("/Users", _) => return Reply::ok(r#"[{"Id": "u1"}, {"Id": "u2"}]"#),
            ("/Users/u1/Items", "IsFavorite") => String::new(),
            ("/Users/u2/Items", "IsFavorite") => format!("{MOVIE}, {VIRTUAL}"),
            ("/Users/u1/Items", _) => SHOW.to_string(),
            _ => format!("{MOVIE}, {SHOW}, {VIRTUAL}"),
        };
        Reply::ok(format!(r#"{{"Items": [{items}]}}"#))
    });
    let c = client(&server);
    assert_eq!(
        c.favorite_paths().unwrap(),
        HashSet::from(["/hot/Movie A".to_string()])
    );
    assert_eq!(
        c.library_item_ids().unwrap(),
        HashMap::from([
            ("/hot/Movie A".to_string(), "movie-1".to_string()),
            ("/hot/Show A".to_string(), "series-1".to_string()),
        ])
    );
}

/// Favorites are what keep an item on hot storage, and the engine refuses to plan
/// when it can't read them - so every way the listing can break has to come back
/// as an error, never as "nobody has favorites".
#[test]
fn listing_failures_are_errors() {
    for (users, items, want) in [
        ("", "", "listing users: "),
        (
            r#"{"Id": "u1"}"#,
            "",
            "listing users: GET /Users: decoding response",
        ),
        (
            r#"[{"Id": "ok"}, {"Id": "u2"}]"#,
            "",
            "listing items for user u2: ",
        ),
        (
            r#"[{"Id": "u1"}]"#,
            r#"{"Items": {}}"#,
            "/Users/u1/Items: decoding response",
        ),
    ] {
        let server = Server::new(move |r| match r.path.as_str() {
            "/Users" if !users.is_empty() => Reply::ok(users),
            "/Users/ok/Items" => Reply::ok(r#"{"Items": []}"#),
            _ if !items.is_empty() => Reply::ok(items),
            _ => Reply::status(500, "boom"),
        });
        let c = client(&server);
        let e = error(c.favorite_paths());
        assert!(e.contains(want), "{e}");
        assert!(c.library_item_ids().is_err());
    }
}

/// Both halves of the hint are sent: the folder the item left, so the stale entry
/// there gets revalidated away, and the folder it now occupies.
#[test]
fn reports_vacated_and_occupied_paths() {
    let item = MovedItem {
        old_path: "/hot/Movie A".into(),
        ..moved("Movie A", "/cold/Movie A")
    };
    let server = Server::fixed(204, "");
    client(&server)
        .report_moved(std::slice::from_ref(&item))
        .unwrap();
    let sent: Vec<_> = server
        .requests_to("/Library/Media/Updated")
        .iter()
        .map(Request::json)
        .collect();
    assert_eq!(
        sent,
        [
            json!({"Updates": [{"Path": "/hot/Movie A", "UpdateType": "Deleted"}]}),
            json!({"Updates": [{"Path": "/cold/Movie A", "UpdateType": "Created"}]}),
        ]
    );

    let busy = Server::fixed(503, "busy");
    let e = error(client(&busy).report_moved(&[item]));
    assert!(
        e.contains("reporting vacated paths") && e.contains("reporting new paths"),
        "{e}"
    );
}

const MOVED_MOVIE: &str = r#"{"Items": [{"Id": "cold-movie-1", "Type": "Movie",
    "Path": "/cold/Movie A/Movie A.mkv"}]}"#;

/// The ID is re-resolved from the item's NEW path, since Jellyfin hashes paths into
/// IDs. Resolving reports nothing itself: Jellyfin restarts its timer for a path
/// that's reported again, pushing back the very rescan this waits on.
#[test]
fn resolves_the_new_path_and_refreshes_that_item() {
    let server = one_user(|_| Reply::ok(MOVED_MOVIE));
    let mut c = client(&server);
    // Unset poll settings mean the defaults, not "out of time".
    (c.resolve_poll_interval, c.resolve_timeout) = Default::default();
    c.resolve_and_refresh(&[moved("Movie A", "/cold/Movie A")])
        .unwrap();
    assert_eq!(writes(&server), ["POST /Items/cold-movie-1/Refresh"]);
}

/// Two distinct items can share a title. They are different files in different
/// folders, so both can fail independently and an operator needs to see both.
#[test]
fn every_unresolved_item_is_reported() {
    let server = one_user(|_| Reply::ok(r#"{"Items": []}"#));
    let mut c = client(&server);
    c.resolve_timeout = Duration::from_millis(200);
    let e = error(c.resolve_and_refresh(&[
        moved("The Thing", "/cold/The Thing (1982)"),
        moved("The Thing", "/cold/The Thing (2011)"),
    ]));
    assert_eq!(
        e,
        "could not refresh 2 item(s) in Jellyfin: \
         The Thing: no Jellyfin item appeared at /cold/The Thing (1982) within 200ms; \
         The Thing: no Jellyfin item appeared at /cold/The Thing (2011) within 200ms"
    );
    // A fixed 1ms interval would be up to 200 listings; backing off to the 8ms cap
    // is about 30.
    let polls = server.requests_to("/Users/u1/Items").len();
    assert!((2..=60).contains(&polls), "polled {polls} times");
}

#[test]
fn backoff_never_polls_faster_than_configured() {
    let secs = Duration::from_secs;
    let ceiling = resolve_backoff_ceiling;
    assert_eq!(ceiling(secs(10)), MAX_RESOLVE_POLL_INTERVAL);
    assert_eq!(ceiling(Duration::from_millis(1)), Duration::from_millis(8));
    assert_eq!(
        ceiling(MAX_RESOLVE_POLL_INTERVAL),
        MAX_RESOLVE_POLL_INTERVAL
    );
    assert_eq!(ceiling(secs(300)), secs(300));
}

/// However long the poll interval, the library is looked at once more when time runs
/// out, even if the look before that ran past the deadline.
#[test]
fn takes_a_last_look_at_the_deadline() {
    for first_look in [0, 100].map(Duration::from_millis) {
        let listings = AtomicUsize::new(0);
        let server = one_user(move |_| {
            if listings.fetch_add(1, Ordering::SeqCst) > 0 {
                return Reply::ok(MOVED_MOVIE);
            }
            std::thread::sleep(first_look);
            Reply::ok(r#"{"Items": []}"#)
        });
        let mut c = client(&server);
        c.resolve_poll_interval = Duration::from_secs(3600);
        c.resolve_timeout = Duration::from_millis(50);
        c.resolve_and_refresh(&[moved("Movie A", "/cold/Movie A")])
            .unwrap();
        assert_eq!(writes(&server), ["POST /Items/cold-movie-1/Refresh"]);
    }
}

/// A failed library listing is one bad look, and an item that resolves but 404s on
/// refresh was listed from a stale index. Neither gives up on the item.
#[test]
fn recovers_from_stale_lookups() {
    let listings = AtomicUsize::new(0);
    let server = Server::new(move |r| match r.path.as_str() {
        "/Users" => Reply::ok(r#"[{"Id": "u1"}]"#),
        "/Users/u1/Items" => match listings.fetch_add(1, Ordering::SeqCst) {
            0 => Reply::status(503, "busy"),
            1 => Reply::ok(MOVED_MOVIE.replace("cold-movie-1", "stale")),
            _ => Reply::ok(MOVED_MOVIE.replace("cold-movie-1", "fresh")),
        },
        "/Items/stale/Refresh" => Reply::not_found(),
        _ => Reply::status(204, ""),
    });
    client(&server)
        .resolve_and_refresh(&[moved("Movie A", "/cold/Movie A")])
        .unwrap();
    assert_eq!(
        writes(&server),
        ["POST /Items/stale/Refresh", "POST /Items/fresh/Refresh"]
    );
}

#[test]
fn a_rejected_refresh_is_reported() {
    let server = Server::new(|r| match r.path.as_str() {
        "/Users" => Reply::ok(r#"[{"Id": "u1"}]"#),
        "/Users/u1/Items" => Reply::ok(MOVED_MOVIE),
        _ => Reply::status(500, "refresh queue full"),
    });
    let e = error(client(&server).resolve_and_refresh(&[moved("Movie A", "/cold/Movie A")]));
    assert!(
        e.starts_with("could not refresh 1 item(s) in Jellyfin: Movie A: POST /Items/"),
        "{e}"
    );
}
