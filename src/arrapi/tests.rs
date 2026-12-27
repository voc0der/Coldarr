use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::model::MediaItem;
use crate::testserver::{Reply, Request, Server};

fn radarr(server: &Server) -> RadarrClient {
    RadarrClient::new(&server.url, "key")
}

fn sonarr(server: &Server) -> SonarrClient {
    SonarrClient::new(&server.url, "key")
}

fn error<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
    format!("{:#}", result.unwrap_err())
}

/// Radarr/Sonarr can answer an error with a whole HTML page, which would
/// otherwise swamp the log line or GUI banner the error lands in.
#[test]
fn long_error_bodies_are_truncated() {
    let mut e = StatusError {
        method: "GET".into(),
        path: "/api/v3/movie".into(),
        code: 502,
        body: "é".repeat(600),
    };
    let text = e.to_string();
    assert!(text.starts_with("GET /api/v3/movie: unexpected status 502: é"));
    assert!(text.ends_with("é...") && text.matches('é').count() == 250);
    e.body = " Unauthorized\n".into();
    assert!(e.to_string().ends_with(": Unauthorized"));
}

#[test]
fn transport_and_decoding_errors() {
    let invalid = Server::fixed(200, r#"{"version": "#);
    assert!(error(radarr(&invalid).ping()).contains("decoding response"));
    let err = error(radarr(&invalid).rescan_movie(1));
    assert!(err.starts_with("POST /api/v3/command: decoding response: "));

    let gone = SonarrClient::new(&Server::unreachable(), "key");
    assert!(error(gone.ping()).starts_with("GET /api/v3/system/status: "));

    let malformed = RadarrClient::new("http://radarr host:7878", "key");
    assert!(error(malformed.ping()).contains("building request"));

    let cut_short = Server::new(|_| Reply {
        cut_short: 1000,
        ..Reply::ok(r#"{"version": "5.0"}"#)
    });
    assert!(error(radarr(&cut_short).ping()).contains("reading response"));
}

#[test]
fn ping_sends_the_key_and_returns_the_version() {
    let server = Server::new(|r| match (r.path.as_str(), r.header("x-api-key")) {
        ("/api/v3/system/status", "key") => Reply::ok(r#"{"version": "5.1.0"}"#),
        _ => Reply::status(401, "unauthorized"),
    });
    assert_eq!(radarr(&server).ping().unwrap(), "5.1.0");
    assert_eq!(sonarr(&server).ping().unwrap(), "5.1.0");
    let bad = RadarrClient::new(&format!("{}/", server.url), "bad-key");
    assert!(error(bad.ping()).ends_with("unexpected status 401: unauthorized"));
}

/// Fakes the command queue: POST starts a command, and polling it reports
/// `statuses` in order, repeating the last one.
fn command_server(statuses: &'static [&'static str]) -> Server {
    let polls = AtomicUsize::new(0);
    Server::new(move |r| match (r.method.as_str(), r.path.as_str()) {
        ("POST", "/api/v3/command") => Reply::ok(r#"{"id": 42, "status": "queued"}"#),
        ("GET", "/api/v3/command/42") => {
            let poll = polls.fetch_add(1, Ordering::SeqCst);
            let status = statuses[poll.min(statuses.len() - 1)];
            Reply::json(&json!({"id": 42, "status": status}))
        }
        _ => Reply::not_found(),
    })
}

#[test]
fn rescans_start_the_command_for_that_item() {
    let server = command_server(&["completed"]);
    radarr(&server).rescan_movie(5).unwrap();
    sonarr(&server).rescan_series(7).unwrap();
    let sent: Vec<_> = server
        .requests_to("/api/v3/command")
        .iter()
        .map(Request::json)
        .collect();
    assert_eq!(
        sent,
        [
            json!({"name": "RescanMovie", "movieId": 5}),
            json!({"name": "RescanSeries", "seriesId": 7}),
        ]
    );
}

/// A rescan is only useful once the app has actually finished it - returning on
/// the first "started" would have the caller read the size from before it.
#[test]
fn rescans_wait_for_the_command_to_finish() {
    let server = command_server(&["started", "completed"]);
    let mut client = sonarr(&server);
    client.c.poll_interval = Duration::from_millis(50);
    let start = Instant::now();
    client.rescan_series(7).unwrap();
    assert_eq!(server.requests_to("/api/v3/command/42").len(), 2);
    assert!(start.elapsed() >= client.c.poll_interval);
}

#[test]
fn a_command_that_ends_badly_is_an_error() {
    for (statuses, status) in [
        (&["failed"] as &'static [_], "failed"),
        (&["aborted"], "aborted"),
        (&["cancelled"], "cancelled"),
        (&["orphaned"], "orphaned"),
    ] {
        let server = command_server(statuses);
        let e = error(radarr(&server).rescan_movie(5));
        assert_eq!(e, format!("command 42 ended with status {status:?}"));
    }
}

/// Once a command is running, not being able to ask how it's doing is a failure -
/// never taken for done.
#[test]
fn losing_track_of_a_command_is_an_error() {
    let disabled = Server::fixed(500, "commands disabled");
    assert!(error(sonarr(&disabled).rescan_series(7)).starts_with("POST /api/v3/command: "));

    let restarting = Server::new(|r| match r.method.as_str() {
        "POST" => Reply::ok(r#"{"id": 42, "status": "queued"}"#),
        _ => Reply::status(503, "restarting"),
    });
    assert!(error(radarr(&restarting).rescan_movie(5)).starts_with("GET /api/v3/command/42: "));
}

/// A command that never finishes - stuck behind a long queue, say - can't hold
/// its caller forever.
#[test]
fn a_command_that_never_finishes_is_given_up_on() {
    let server = command_server(&["queued"]);
    let mut client = radarr(&server);
    assert_eq!(client.c.command_timeout, Duration::from_secs(120));
    client.c.command_timeout = Duration::from_millis(30);
    client.c.poll_interval = Duration::from_millis(10);
    let e = error(client.rescan_movie(5));
    assert!(e.starts_with("command 42 did not finish within "));
    assert!(e.ends_with("(last status \"queued\")"));
}

/// Answers the lookups a fetch makes, except that `failing` answers 500.
fn library(items: &'static str, queue: &'static str, failing: &'static str) -> Server {
    Server::new(move |r| match r.path.as_str() {
        path if path == failing => Reply::status(500, "boom"),
        "/api/v3/movie" | "/api/v3/series" => Reply::ok(items),
        "/api/v3/tag" => {
            Reply::ok(r#"[{"id": 1, "label": "keep-hot"}, {"id": 2, "label": "kids"}]"#)
        }
        "/api/v3/qualityprofile" => Reply::ok(r#"[{"id": 10, "name": "HD-1080p"}]"#),
        "/api/v3/queue" => Reply::ok(queue),
        _ => Reply::not_found(),
    })
}

/// Every lookup a fetch makes is load-bearing, so any failing fails it all.
#[test]
fn any_failed_lookup_fails_the_fetch() {
    for failing in ["/api/v3/tag", "/api/v3/qualityprofile", "/api/v3/queue"] {
        let server = library("[]", r#"{"records": []}"#, failing);
        assert!(error(radarr(&server).fetch_movies()).contains(failing));
        assert!(error(sonarr(&server).fetch_series()).contains(failing));
    }
    let server = library("[]", "{}", "/api/v3/movie");
    assert!(radarr(&server).fetch_movies().is_err());
    let server = library("[]", "{}", "/api/v3/series");
    assert!(sonarr(&server).fetch_series().is_err());
}

#[test]
fn fetches_movies() {
    let server = library(
        r#"[
            {"id": 1, "title": "Released", "titleSlug": "released", "path": "/hot/Released",
             "rootFolderPath": "/hot", "qualityProfileId": 10, "monitored": true, "hasFile": true,
             "added": "2020-05-01T10:00:00Z", "tags": [2, 99], "sizeOnDisk": 1000, "status": "released"},
            {"id": 2, "title": "Unreleased", "qualityProfileId": 11, "tags": null, "status": "tba"}
        ]"#,
        r#"{"records": [{"movieId": 2}, {"movieId": 0}]}"#,
        "",
    );
    let items = radarr(&server).fetch_movies().unwrap();
    assert_eq!(
        items[0],
        MediaItem {
            id: 1,
            title: "Released".into(),
            title_slug: "released".into(),
            path: "/hot/Released".into(),
            root_folder_path: "/hot".into(),
            size_bytes: 1000,
            added: crate::time::Time::parse("2020-05-01T10:00:00Z").unwrap(),
            // Unknown tags are dropped.
            tags: vec!["kids".into()],
            quality_profile_name: "HD-1080p".into(),
            monitored: true,
            has_file: true,
            ..MediaItem::default()
        }
    );
    assert!(items[1].upcoming && items[1].in_active_queue);
    assert_eq!(items[1].quality_profile_name, "");
    assert_eq!(items.len(), 2);
}

#[test]
fn fetches_series() {
    let server = library(
        r#"[
            {"id": 1, "status": "ended", "statistics": {"sizeOnDisk": 500, "episodeFileCount": 10}},
            {"id": 2, "status": "upcoming", "statistics": {"sizeOnDisk": 0, "episodeFileCount": 0}},
            {"id": 3, "status": "continuing", "previousAiring": "2024-01-02T03:04:05Z", "tags": [1],
             "qualityProfileId": 10, "statistics": {"sizeOnDisk": 200, "episodeFileCount": 5}}
        ]"#,
        r#"{"records": [{"seriesId": 3}, {"seriesId": 0}]}"#,
        "",
    );
    let items = sonarr(&server).fetch_series().unwrap();
    let [ended, upcoming, continuing] = &items[..] else {
        panic!("{items:?}");
    };
    assert!(ended.ended && !ended.upcoming && ended.has_file && !ended.in_active_queue);
    assert!(!upcoming.ended && upcoming.upcoming && !upcoming.has_file);
    assert!(!continuing.ended && !continuing.upcoming && continuing.in_active_queue);
    assert_eq!(continuing.tags, ["keep-hot"]);
    assert_eq!(continuing.quality_profile_name, "HD-1080p");
    assert_eq!(continuing.size_bytes, 200);
    assert_eq!(
        continuing.last_aired.unwrap().to_string(),
        "2024-01-02T03:04:05Z"
    );
    assert_eq!(continuing.arr_app, crate::model::ArrApp::Sonarr);
}

#[test]
fn cutoff_lists_are_read_to_the_last_page() {
    let server = Server::new(|r| match r.query("page").as_str() {
        "1" => Reply::ok(
            r#"{"records": [{"id": 1, "seriesId": 7}, {"id": 2, "seriesId": 7}], "totalRecords": 3}"#,
        ),
        "2" => Reply::ok(r#"{"records": [{"id": 3, "seriesId": 8}], "totalRecords": 3}"#),
        _ => Reply::not_found(),
    });
    let movies = radarr(&server).cutoff_unmet_movie_ids().unwrap();
    assert_eq!(movies, HashSet::from([1, 2, 3]));
    let series = sonarr(&server).cutoff_unmet_series_ids().unwrap();
    assert_eq!(series, HashSet::from([7, 8]));
    assert_eq!(server.requests().len(), 4);
    assert!(
        server
            .requests()
            .iter()
            .all(|r| r.query("monitored") == "true")
    );
}

#[test]
fn link_targets_by_id() {
    let server = Server::fixed(
        200,
        r#"[{"id": 1, "titleSlug": "a", "path": "/cold/A"}, {"id": 2, "titleSlug": "b", "path": "/hot/B"}]"#,
    );
    let target = |slug: &str, path: &str| LinkTarget {
        title_slug: slug.into(),
        path: path.into(),
    };
    let want = HashMap::from([(1, target("a", "/cold/A")), (2, target("b", "/hot/B"))]);
    assert_eq!(radarr(&server).link_targets().unwrap(), want);
    assert_eq!(sonarr(&server).link_targets().unwrap(), want);
}

/// Anything but a 404 is a real failure, not "the item is gone".
#[test]
fn item_sizes() {
    let server = Server::new(|r| match r.path.as_str() {
        "/api/v3/movie/5" => Reply::ok(r#"{"id": 5, "sizeOnDisk": 12345, "path": "/hot/Movie"}"#),
        "/api/v3/series/7" => {
            Reply::ok(r#"{"id": 7, "path": "/cold/Show", "statistics": {"sizeOnDisk": 1234}}"#)
        }
        "/api/v3/movie/9" | "/api/v3/series/9" => Reply::status(500, "boom"),
        _ => Reply::not_found(),
    });
    let size = |size_bytes, path: &str| {
        Some(ItemSize {
            size_bytes,
            path: path.into(),
        })
    };
    let (radarr, sonarr) = (radarr(&server), sonarr(&server));
    assert_eq!(radarr.movie_size(5).unwrap(), size(12345, "/hot/Movie"));
    assert_eq!(sonarr.series_size(7).unwrap(), size(1234, "/cold/Show"));
    assert_eq!(radarr.movie_size(99).unwrap(), None);
    assert_eq!(sonarr.series_size(99).unwrap(), None);
    assert!(radarr.movie_size(9).is_err());
    assert!(sonarr.series_size(9).is_err());
}

#[test]
fn moves() {
    let server = Server::fixed(200, "");
    let (radarr, sonarr) = (radarr(&server), sonarr(&server));
    radarr.move_movies(&[], "/cold").unwrap();
    sonarr.move_series(&[], "/cold").unwrap();
    assert!(
        server.requests().is_empty(),
        "nothing to move, so nothing asked"
    );

    radarr.move_movies(&[1, 2], "/cold").unwrap();
    sonarr.move_series(&[3], "/cold/tv").unwrap();
    let requests = server.requests();
    assert_eq!(requests[0].method, "PUT");
    assert_eq!(requests[0].path, "/api/v3/movie/editor");
    assert_eq!(requests[0].header("content-type"), "application/json");
    assert_eq!(
        requests[0].json(),
        json!({"movieIds": [1, 2], "rootFolderPath": "/cold", "moveFiles": true})
    );
    assert_eq!(requests[1].path, "/api/v3/series/editor");
    assert_eq!(
        requests[1].json(),
        json!({"seriesIds": [3], "rootFolderPath": "/cold/tv", "moveFiles": true})
    );
}

/// The counting rules that make this the reliable "is anything still physically
/// copying" signal: only queued/started commands count, and only move-type ones,
/// matched case-insensitively by name.
#[test]
fn counts_active_move_commands() {
    let server = Server::fixed(
        200,
        r#"[
            {"id": 1, "name": "MoveMovie", "status": "started"},
            {"id": 2, "name": "MoveMovie", "status": "queued"},
            {"id": 3, "name": "MoveMovie", "status": "completed"},
            {"id": 4, "name": "RefreshMovie", "status": "started"},
            {"id": 5, "name": "movescanfolder", "status": "started"}
        ]"#,
    );
    assert_eq!(radarr(&server).active_move_commands().unwrap(), 3);
    assert_eq!(sonarr(&server).active_move_commands().unwrap(), 3);
}

/// In particular, a failure to read the command queue must never be "0 active
/// moves" - callers treat an error as "cannot prove it's safe to move".
#[test]
fn failed_lookups_are_errors() {
    let server = Server::fixed(500, "boom");
    let (radarr, sonarr) = (radarr(&server), sonarr(&server));
    let lidarr = LidarrClient::new(&server.url, "key");
    assert!(radarr.active_move_commands().is_err());
    assert!(sonarr.active_move_commands().is_err());
    assert!(radarr.link_targets().is_err());
    assert!(sonarr.link_targets().is_err());
    assert!(radarr.cutoff_unmet_movie_ids().is_err());
    assert!(sonarr.cutoff_unmet_series_ids().is_err());
    assert!(sonarr.busy_series_ids().is_err());
    assert!(sonarr.queue_download_ids().is_err());
    assert!(radarr.imported("x").is_err());
    assert!(lidarr.artist_paths().is_err());
    assert!(!is_not_found(&radarr.ping().unwrap_err()));
}

/// One app's queue, paginated, and its history.
fn downloads_server(root: &'static str, queue: Vec<String>, history: serde_json::Value) -> Server {
    Server::new(
        move |r| match r.path.strip_prefix(root).unwrap_or_default() {
            "/queue" => {
                let page: usize = r.query("page").parse().unwrap();
                let size: usize = r.query("pageSize").parse().unwrap();
                let start = ((page - 1) * size).min(queue.len());
                let end = (start + size).min(queue.len());
                let records: Vec<_> = queue[start..end]
                    .iter()
                    .map(|id| json!({"downloadId": id}))
                    .collect();
                Reply::json(&json!({"records": records, "totalRecords": queue.len()}))
            }
            "/history" => Reply::json(&json!({"records": history})),
            "/system/status" => Reply::ok(r#"{"version": "2.9.6"}"#),
            "/artist" => Reply::ok(r#"[{"path": "/music/Artist A"}, {"path": ""}]"#),
            _ => Reply::not_found(),
        },
    )
}

#[test]
fn every_page_of_the_queue_is_read() {
    let mut queue: Vec<_> = (0..300).map(|i| format!("hash{i}")).collect();
    queue.push(String::new()); // a usenet item without an ID is skipped
    let server = downloads_server("/api/v3", queue, json!([]));
    let ids = radarr(&server).queue_download_ids().unwrap();
    assert_eq!(ids.len(), 300);
    assert!(ids.contains("HASH299"));
    // Without this, downloads it can't match to a library item would be missed.
    assert!(
        server
            .requests()
            .iter()
            .all(|r| r.query("includeUnknownMovieItems") == "true")
    );
    sonarr(&server).queue_download_ids().unwrap();
    let last = server.requests().pop().unwrap();
    assert_eq!(last.query("includeUnknownSeriesItems"), "true");
}

#[test]
fn imported_only_by_an_import_event_for_that_download() {
    // Only a grab for this download, and an import for a different one - which is
    // also what an app that ignored the filter would send back.
    let other = json!({"downloadId": "OTHER", "eventType": "downloadFolderImported"});
    let grabbed = json!({"downloadId": "ABC123", "eventType": "grabbed"});
    let server = downloads_server("/api/v3", Vec::new(), json!([other, grabbed]));
    assert!(!sonarr(&server).imported("abc123").unwrap());
    // The apps store download IDs upper-cased and match exactly.
    assert_eq!(server.requests()[0].query("downloadId"), "ABC123");

    let done = json!({"downloadId": "abc123", "eventType": "downloadFolderImported"});
    let server = downloads_server("/api/v3", Vec::new(), json!([other, grabbed, done]));
    assert!(sonarr(&server).imported("abc123").unwrap());
    assert!(radarr(&server).imported("ABC123").unwrap());
}

#[test]
fn lidarr() {
    let history = json!([
        {"downloadId": "ALBUM1", "eventType": "trackFileImported"},
        {"downloadId": "ALBUM1", "eventType": "albumImportIncomplete"},
        {"downloadId": "ALBUM2", "eventType": "downloadImported"},
    ]);
    let server = downloads_server("/api/v1", vec!["album3".into()], history);
    let lidarr = LidarrClient::new(&server.url, "key");
    assert_eq!(lidarr.ping().unwrap(), "2.9.6");
    assert!(!lidarr.imported("album1").unwrap(), "only partly imported");
    assert!(lidarr.imported("album2").unwrap());
    let ids = lidarr.queue_download_ids().unwrap();
    assert_eq!(ids, HashSet::from(["ALBUM3".to_string()]));
    assert_eq!(
        server
            .requests()
            .pop()
            .unwrap()
            .query("includeUnknownArtistItems"),
        "true"
    );
    assert_eq!(lidarr.artist_paths().unwrap(), ["/music/Artist A"]);
}
