use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

use super::moved::{
    ITEM_UPDATE_OPTIONAL_FIELDS, MAX_RESOLVE_POLL_INTERVAL, resolve_backoff_ceiling,
};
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

fn time(s: &str) -> Time {
    Time::parse(s).unwrap()
}

fn moved(title: &str, new_path: &str, dates: &[(&str, &str)]) -> MovedItem {
    MovedItem {
        title: title.into(),
        old_path: String::new(),
        new_path: new_path.into(),
        added_dates: dates
            .iter()
            .map(|(rel, at)| (rel.to_string(), time(at)))
            .collect(),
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
        ..moved("A", "", &[])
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
        let (snapshot, result) = c.snapshot_added_dates(&["/hot/Movie A"]);
        assert!(snapshot.is_empty() && result.is_err());
    }
}

/// Both halves of the hint are sent: the folder the item left, so the stale entry
/// there gets revalidated away, and the folder it now occupies.
#[test]
fn reports_vacated_and_occupied_paths() {
    let item = MovedItem {
        old_path: "/hot/Movie A".into(),
        ..moved("Movie A", "/cold/Movie A", &[])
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

/// A snapshot is keyed by the folder Radarr/Sonarr name, then each file's path
/// inside it, which is the part a move leaves alone. A series contributes its
/// episodes rather than itself, since Recently Added dates episodes, and they are
/// listed as an administrator, whom parental controls don't hide episodes from.
#[test]
fn snapshots_movies_and_episodes() {
    let server = Server::new(|r| match (r.path.as_str(), r.query("ParentId").as_str()) {
        ("/Users", _) => {
            Reply::ok(r#"[{"Id": "kid"}, {"Id": "admin", "Policy": {"IsAdministrator": true}}]"#)
        }
        ("/Users/admin/Items", "series-1") => Reply::ok(
            r#"{"Items": [
                {"Id": "ep-1", "Path": "/hot/Show A/Season 01/S01E01.mkv", "DateCreated": "2020-01-02T03:04:05.0000000Z"},
                {"Id": "ep-2", "Path": "/hot/Show A/Season 01/S01E02.mkv", "DateCreated": "2020-01-09T03:04:05.1234567"},
                {"Id": "ep-elsewhere", "Path": "/elsewhere/S00E01.mkv", "DateCreated": "2020-01-02T00:00:00Z"},
                {"Id": "ep-undated", "Path": "/hot/Show A/Season 01/S01E03.mkv", "DateCreated": ""},
                {"Id": "ep-missing", "DateCreated": "2020-01-16T00:00:00.0000000Z"}
            ]}"#,
        ),
        (_, "") => Reply::ok(
            r#"{"Items": [
                {"Id": "movie-1", "Type": "Movie", "Path": "/hot/Movie A/Movie A.mkv", "DateCreated": "2021-03-14T12:00:00.0000000Z"},
                {"Id": "undated", "Type": "Movie", "Path": "/hot/Undated/Undated.mkv"},
                {"Id": "series-1", "Type": "Series", "Path": "/hot/Show A", "DateCreated": "2019-05-01T00:00:00.0000000Z"}
            ]}"#,
        ),
        _ => Reply::status(500, "only the admin should be asked for episodes"),
    });
    let (snapshot, result) = client(&server).snapshot_added_dates(&[
        "/hot/Movie A/",
        "/hot/Show A",
        "/hot/Undated",
        "/hot/Unknown",
    ]);
    result.unwrap();
    assert_eq!(
        snapshot,
        HashMap::from([
            (
                "/hot/Movie A".to_string(),
                AddedDates::from([("Movie A.mkv".to_string(), time("2021-03-14T12:00:00Z"))]),
            ),
            (
                "/hot/Show A".to_string(),
                AddedDates::from([
                    (
                        "Season 01/S01E01.mkv".to_string(),
                        time("2020-01-02T03:04:05Z")
                    ),
                    // No zone designator: read as the UTC Jellyfin stores.
                    (
                        "Season 01/S01E02.mkv".to_string(),
                        time("2020-01-09T03:04:05.1234567Z")
                    ),
                ]),
            ),
        ])
    );
}

#[test]
fn one_bad_series_keeps_the_rest_of_a_snapshot() {
    let server = one_user(|r| match r.query("ParentId").as_str() {
        "down" => Reply::status(500, "boom"),
        "garbled" => Reply::ok(r#"{"Items": {}}"#),
        "ok" => Reply::ok(
            r#"{"Items": [{"Id": "ep", "Path": "/hot/A/S01E01.mkv", "DateCreated": "2020-01-02T00:00:00Z"}]}"#,
        ),
        _ => Reply::ok(
            r#"{"Items": [{"Id": "ok", "Type": "Series", "Path": "/hot/A"},
                          {"Id": "down", "Type": "Series", "Path": "/hot/B"},
                          {"Id": "garbled", "Type": "Series", "Path": "/hot/C"}]}"#,
        ),
    });
    let (snapshot, result) = client(&server).snapshot_added_dates(&["/hot/A", "/hot/B", "/hot/C"]);
    let e = error(result);
    assert!(
        e.contains("listing episodes of /hot/B") && e.contains("listing episodes of /hot/C"),
        "{e}"
    );
    assert_eq!(snapshot.keys().collect::<Vec<_>>(), ["/hot/A"]);
}

const MOVED_MOVIE: &str = r#"{"Items": [{"Id": "cold-movie-1", "Type": "Movie",
    "Path": "/cold/Movie A/Movie A.mkv", "DateCreated": "2026-09-30T02:15:00.0000000Z"}]}"#;

/// The ID is re-resolved from the item's NEW path, since Jellyfin hashes paths into
/// IDs. Resolving reports nothing itself: Jellyfin restarts its timer for a path
/// that's reported again, pushing back the very rescan this waits on.
#[test]
fn resolves_the_new_path_and_refreshes_that_item() {
    let server = one_user(|_| Reply::ok(MOVED_MOVIE));
    let mut c = client(&server);
    // Unset poll settings mean the defaults, not "out of time".
    (c.resolve_poll_interval, c.resolve_timeout) = Default::default();
    c.resolve_and_refresh(&[moved("Movie A", "/cold/Movie A", &[])])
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
        moved("The Thing", "/cold/The Thing (1982)", &[]),
        moved("The Thing", "/cold/The Thing (2011)", &[]),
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

/// The date is written before the full refresh, so that refresh re-derives anything
/// a scan racing the write could have reverted. And the item goes back exactly as
/// read, with only the date changed and the optional collections dropped, so it can
/// neither blank a field Jellyfin always overwrites nor rewrite the cast.
#[test]
fn puts_back_the_date_added_before_refreshing() {
    let server = one_user(|r| match r.path.as_str() {
        "/Users/u1/Items" => Reply::ok(MOVED_MOVIE),
        _ => Reply::ok(
            r#"{"Id": "cold-movie-1", "Name": "Movie A", "Overview": "A <film> & more",
                "LockData": true, "CommunityRating": 7.40, "RunTimeTicks": 12345678901234567890,
                "DateCreated": "2026-09-30T02:15:00.0000000Z", "People": [{"Name": "Someone"}],
                "Genres": ["Drama"], "Tags": ["kept"], "ProviderIds": {"Tmdb": "603"},
                "LockedFields": [], "Studios": [], "Taglines": [], "ProductionLocations": [],
                "NeverHeardOf": {"kept": 1}}"#,
        ),
    });
    let item = moved(
        "Movie A",
        "/cold/Movie A",
        &[("Movie A.mkv", "2021-03-14T12:00:00Z")],
    );
    client(&server).resolve_and_refresh(&[item]).unwrap();
    assert_eq!(
        writes(&server),
        [
            "POST /Items/cold-movie-1",
            "POST /Items/cold-movie-1/Refresh"
        ]
    );
    let update = server.requests_to("/Items/cold-movie-1").remove(0);
    assert_eq!(update.header("content-type"), "application/json");
    let sent = update.json();
    assert_eq!(sent["DateCreated"], "2021-03-14T12:00:00.0000000Z");
    assert_eq!(sent["Overview"], "A <film> & more");
    assert_eq!(sent["NeverHeardOf"], json!({"kept": 1}));
    assert_eq!(sent["LockData"], Value::Bool(true));
    for &field in ITEM_UPDATE_OPTIONAL_FIELDS {
        assert!(sent.get(field).is_none(), "{field} would be rewritten");
    }
    // Numbers go back digit for digit.
    assert!(update.text().contains(r#""CommunityRating":7.40"#));
    assert!(
        update
            .text()
            .contains(r#""RunTimeTicks":12345678901234567890"#)
    );
}

/// A move within one filesystem keeps a file's creation time, and a date older than
/// the snapshot was set by something else. Neither is written.
#[test]
fn leaves_dates_the_move_did_not_change() {
    let server = one_user(|_| {
        Reply::ok(
            r#"{"Items": [
                {"Id": "same", "Type": "Movie", "Path": "/cold/Same/Same.mkv", "DateCreated": "2021-03-14T12:00:00.5000000Z"},
                {"Id": "older", "Type": "Movie", "Path": "/cold/Older/Older.mkv", "DateCreated": "2019-01-01T00:00:00.0000000Z"}
            ]}"#,
        )
    });
    client(&server)
        .resolve_and_refresh(&[
            moved(
                "Same",
                "/cold/Same",
                &[("Same.mkv", "2021-03-14T12:00:00Z")],
            ),
            moved(
                "Older",
                "/cold/Older",
                &[("Older.mkv", "2021-03-14T12:00:00Z")],
            ),
        ])
        .unwrap();
    let mut refreshed = writes(&server);
    refreshed.sort();
    assert_eq!(
        refreshed,
        ["POST /Items/older/Refresh", "POST /Items/same/Refresh"]
    );
}

/// A date that can't be put back isn't fatal - the item still gets its artwork
/// refresh. And the update sends the whole item back, so one that couldn't be read
/// whole isn't sent.
#[test]
fn a_failed_date_write_does_not_block_the_refresh() {
    let server = one_user(|r| match r.path.as_str() {
        "/Users/u1/Items" => Reply::ok(MOVED_MOVIE),
        _ => Reply::ok(r#"["not an item"]"#),
    });
    let item = moved(
        "Movie A",
        "/cold/Movie A",
        &[("Movie A.mkv", "2021-03-14T12:00:00Z")],
    );
    client(&server).resolve_and_refresh(&[item]).unwrap();
    assert_eq!(writes(&server), ["POST /Items/cold-movie-1/Refresh"]);

    let e = error(client(&server).set_date_created("movie-1", "u1", Time::now()));
    assert!(e.starts_with("reading item movie-1: "), "{e}");
}

const MOVED_EPISODES: [&str; 2] = [
    r#"{"Id": "ep-1", "Path": "/cold/Show A/S01E01.mkv", "DateCreated": "2026-09-30T02:15:00.0000000Z"}"#,
    r#"{"Id": "ep-2", "Path": "/cold/Show A/S01E02.mkv", "DateCreated": "2026-09-30T02:15:00.0000000Z"}"#,
];

/// A series moved to /cold/Show A; `episodes` answers each listing of its episodes,
/// counted from 1.
fn series_server(episodes: impl Fn(usize) -> Reply + Send + Sync + 'static) -> Server {
    let listings = AtomicUsize::new(0);
    one_user(
        move |r| match (r.path.as_str(), r.query("ParentId").as_str()) {
            ("/Users/u1/Items", "") => Reply::ok(
                r#"{"Items": [{"Id": "show", "Type": "Series", "Path": "/cold/Show A", "DateCreated": "2026-09-30T02:15:00Z"}]}"#,
            ),
            ("/Users/u1/Items", _) => episodes(listings.fetch_add(1, Ordering::SeqCst) + 1),
            _ => Reply::ok(r#"{"Name": "Episode"}"#),
        },
    )
}

fn episodes(items: &[&str]) -> Reply {
    Reply::ok(format!(r#"{{"Items": [{}]}}"#, items.join(",")))
}

fn show_a() -> MovedItem {
    moved(
        "Show A",
        "/cold/Show A",
        &[
            ("S01E01.mkv", "2020-01-02T00:00:00Z"),
            ("S01E02.mkv", "2020-01-09T00:00:00Z"),
        ],
    )
}

/// Jellyfin lists a new series as soon as its scan creates it, and only reaches the
/// episodes later in the same scan. The series itself is never updated, which would
/// rewrite the rating of every episode under it.
#[test]
fn waits_for_every_episode_before_putting_dates_back() {
    let server =
        series_server(|listing| episodes(&MOVED_EPISODES[..if listing < 3 { 1 } else { 2 }]));
    client(&server).resolve_and_refresh(&[show_a()]).unwrap();
    assert_eq!(
        writes(&server),
        [
            "POST /Items/ep-1",
            "POST /Items/ep-2",
            "POST /Items/show/Refresh"
        ]
    );
}

/// An episode that never reappears must cost neither the rest of the series its
/// dates nor the series its artwork refresh.
#[test]
fn puts_back_what_arrived_by_the_deadline() {
    let server = series_server(|_| episodes(&MOVED_EPISODES[..1]));
    let mut c = client(&server);
    c.resolve_timeout = Duration::from_millis(200);
    c.resolve_and_refresh(&[show_a()]).unwrap();
    assert_eq!(
        writes(&server),
        ["POST /Items/ep-1", "POST /Items/show/Refresh"]
    );
}

/// An episode listing slow enough to carry its round past the deadline doesn't make
/// that round the last: another follows, and puts back what arrived.
#[test]
fn a_round_that_overruns_the_deadline_is_not_the_last() {
    let server = series_server(|listing| {
        if listing == 1 {
            std::thread::sleep(Duration::from_millis(100));
        }
        episodes(&MOVED_EPISODES[..1])
    });
    let mut c = client(&server);
    c.resolve_poll_interval = Duration::from_secs(3600);
    c.resolve_timeout = Duration::from_millis(50);
    c.resolve_and_refresh(&[show_a()]).unwrap();
    assert_eq!(
        writes(&server),
        ["POST /Items/ep-1", "POST /Items/show/Refresh"]
    );
}

/// A listing that fails may have caught Jellyfin mid-scan, so it's tried again while
/// there's time; at the deadline the artwork is still refreshed.
#[test]
fn unlistable_episodes_still_get_the_series_refreshed() {
    let server = series_server(|_| Reply::status(500, "scan in progress"));
    let mut c = client(&server);
    c.resolve_poll_interval = Duration::from_secs(3600);
    c.resolve_timeout = Duration::from_millis(300);
    c.resolve_and_refresh(&[show_a()]).unwrap();
    assert_eq!(writes(&server), ["POST /Items/show/Refresh"]);
    // One look before the deadline and one at it, each after a library listing.
    assert_eq!(server.requests_to("/Users/u1/Items").len(), 4);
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
        .resolve_and_refresh(&[moved("Movie A", "/cold/Movie A", &[])])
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
    let e = error(client(&server).resolve_and_refresh(&[moved("Movie A", "/cold/Movie A", &[])]));
    assert!(
        e.starts_with("could not refresh 1 item(s) in Jellyfin: Movie A: POST /Items/"),
        "{e}"
    );
}

#[test]
fn reads_dates_with_and_without_a_zone() {
    let date = |raw: &str| serde_json::from_str::<Date>(raw).map(|d| d.0);
    assert_eq!(
        date(r#""2021-03-14T12:00:00.0000000Z""#).unwrap(),
        time("2021-03-14T12:00:00Z")
    );
    assert_eq!(
        date(r#""2021-03-14T14:00:00+02:00""#).unwrap(),
        time("2021-03-14T12:00:00Z")
    );
    assert_eq!(
        date(r#""2021-03-14T12:00:00.1234567""#).unwrap(),
        time("2021-03-14T12:00:00.1234567Z")
    );
    assert!(date(r#""last Tuesday""#).is_err());
    assert!(date("1615723200").is_err());
}
