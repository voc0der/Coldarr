use std::path::Path;

use serde_json::{Value, json};

use super::*;
use crate::history::{Record, Store};
use crate::model::ArrApp;
use crate::testserver::{Reply, Server as Fake};
use crate::time::{Time, days};

const GIB: i64 = 1 << 30;

fn moved(app: ArrApp, id: i64, title: &str, size_bytes: i64) -> Record {
    Record {
        arr_app: app,
        item_id: id,
        title: title.into(),
        from_tier: "hot".into(),
        from_path: "/hot".into(),
        to_tier: "cold".into(),
        to_path: "/cold".into(),
        size_bytes,
        // Later ones have higher IDs.
        moved_at: Time::now().minus(days(100 - id)),
    }
}

impl Setup {
    fn record(&self, records: impl IntoIterator<Item = Record>) {
        let store = Store::load(&self.config.history.path).unwrap();
        for record in records {
            store.append(record).unwrap();
        }
    }
}

impl Site {
    fn refresh_links(&self) {
        let engine = self.server.engine().unwrap();
        let (radarr, sonarr) = (engine.radarr.as_deref(), engine.sonarr.as_deref());
        self.server
            .link_cache
            .refresh(
                radarr,
                sonarr,
                engine.media_library().map(|library| &**library),
            )
            .unwrap();
    }

    /// Starts a check from the History page's form, and reads the page it ends up as.
    fn verify(&self, mode: &str) -> String {
        let response = self.post("/history/verify", &[("page", "1"), ("mode", mode)]);
        assert_eq!(
            location(&response),
            "/history/verify/status",
            "{}",
            text(&response)
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let page = self.page("/history/verify/status");
            if !page.contains("every 2s") {
                return page;
            }
            assert!(std::time::Instant::now() < deadline, "still checking");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

/// The row of a table that mentions `title`.
fn row<'a>(page: &'a str, title: &str) -> &'a str {
    let rows = page.split("<tr>").skip(1);
    rows.map(|row| row.split("</tr>").next().unwrap())
        .find(|row| row.contains(&format!("<td>{title}</td>")))
        .unwrap_or_else(|| panic!("no {title:?} in:\n{page}"))
}

#[test]
fn moves_are_listed_newest_first() {
    let setup = Setup::new();
    let sonarr = Fake::fixed(
        200,
        r#"[{"id": 1, "titleSlug": "show-1", "path": "/cold/Show 1"}]"#,
    );
    setup.connect("sonarr", &sonarr.url);
    setup.record((1..=30).map(|i| moved(ArrApp::Sonarr, i, &format!("Show {i}"), GIB)));
    let site = setup.sign_in();
    site.refresh_links();

    let first = site.page("/history");
    assert_eq!(first.matches("1.0 GB").count(), 25);
    assert!(first.find("Show 30").unwrap() < first.find("Show 29").unwrap());
    assert_has(
        &first,
        &[
            "Show 6<",
            "Page 1 of 2 (30 moves total)",
            "/history?page=2",
            "Older",
        ],
    );
    assert_lacks(&first, &["Show 5<", "Newer"]);

    let last = site.page("/history?page=2");
    assert_eq!(last.matches("1.0 GB").count(), 5);
    assert_has(
        &last,
        &[
            "Page 2 of 2",
            "/history?page=1",
            "Newer",
            "name=\"page\" value=\"2\"",
        ],
    );
    assert_has(
        row(&last, "Show 1"),
        &[&format!("{}/series/show-1", sonarr.url)],
    );
    assert_lacks(&last, &["Older"]);

    for (page, want) in [
        ("99", "Page 2"),
        ("0", "Page 1"),
        ("-3", "Page 1"),
        ("x", "Page 1"),
    ] {
        assert_has(&site.page(&format!("/history?page={page}")), &[want]);
    }
}

#[test]
fn an_empty_or_unreadable_history_says_so() {
    let site = Setup::new().sign_in();
    let page = site.page("/history");
    assert_has(&page, &["No moves recorded yet."]);
    assert_lacks(&page, &["verify-dialog", "alert-error"]);

    std::fs::write(site.at("history.json"), "{").unwrap();
    assert_has(&site.page("/history"), &["alert-error", "parsing history"]);
    assert_has(
        &site.submit("/history/verify", &[]),
        &["alert-error", "parsing history"],
    );
    assert_has(
        &site.page("/history/verify/status"),
        &["No verification has been run yet"],
    );
    let partial = site.get("/history/verify/status/partial");
    assert_eq!(partial.headers["hx-refresh"], "true");
}

/// A record only has the tier paths a move went between, so its links go to wherever the
/// item was last seen - and not to Jellyfin if it has moved since then, as its item there
/// is the one it left behind.
#[test]
fn links_follow_the_item() {
    for (root, moved_since, linked) in [
        ("cold", false, Some("on-cold")),
        ("hot", false, Some("on-hot")),
        ("hot", true, None),
    ] {
        let (setup, radarr) = Setup::library();
        let (hot, cold) = (setup.at("hot"), setup.at("cold"));
        radarr.state().movies = vec![movie(1, "Movie A", &setup.at(root))];
        // Until it re-indexes, Jellyfin knows the movie at both folders.
        let jellyfin = Fake::new(move |request| match request.path.as_str() {
            "/System/Info" => Reply::ok(r#"{"Id": "srv-1"}"#),
            "/Users" => Reply::ok(r#"[{"Id": "u1"}]"#),
            _ => Reply::json(&json!({ "Items": [
                { "Id": "on-hot", "Path": format!("{hot}/Movie A") },
                { "Id": "on-cold", "Path": format!("{cold}/Movie A") },
            ] })),
        });
        setup.connect("jellyfin", &jellyfin.url);
        let mut record = moved(ArrApp::Radarr, 1, "Movie A", GIB);
        if moved_since {
            record.moved_at = Time::now().plus(days(1));
        }
        setup.record([record]);
        let site = setup.sign_in();
        site.refresh_links();

        let page = site.page("/history");
        assert_has(&page, &["/movie/slug-1"]);
        for id in ["on-hot", "on-cold"] {
            let link = format!("{}/web/index.html#/details?id={id}", jellyfin.url);
            assert_eq!(
                page.contains(&link),
                linked == Some(id),
                "{root} {id}:\n{page}"
            );
        }
    }
}

/// The address Coldarr uses may mean nothing to a browser.
#[test]
fn links_prefer_the_external_address() {
    for (external, linked) in [
        ("https://radarr.example.com/", true),
        ("javascript:alert(1)//", false),
        ("radarr", false),
    ] {
        let (setup, radarr) = Setup::library();
        radarr.state().movies = vec![movie(1, "Movie A", &setup.at("cold"))];
        let connection = Connection {
            external_url: external.into(),
            ..connection(&radarr.server.url)
        };
        setup.connections.set("radarr", connection).unwrap();
        setup.record([moved(ArrApp::Radarr, 1, "Movie A", GIB)]);
        let site = setup.sign_in();
        site.refresh_links();
        let page = site.page("/history");
        let link = r#"href="https://radarr.example.com/movie/slug-1""#;
        assert_eq!(page.contains(link), linked, "{external}");
        assert_eq!(page.contains("/movie/slug-1"), linked, "{external}");
    }
}

#[test]
fn a_quick_check_asks_what_the_apps_have_on_record() {
    let setup = Setup::new();
    let radarr = Fake::new(|request| match request.path.as_str() {
        "/api/v3/movie/1" => Reply::ok(r#"{"id": 1, "path": "/c/a", "sizeOnDisk": 10737418240}"#),
        "/api/v3/movie/2" => Reply::ok(r#"{"id": 2, "path": "/c/b", "sizeOnDisk": 12884901888}"#),
        "/api/v3/movie/4" => Reply::not_found(),
        _ => Reply::status(500, "boom"),
    });
    let shrunk = r#"{"id": 3, "path": "/c/d", "statistics": {"sizeOnDisk": 5368709120}}"#;
    let sonarr = Fake::fixed(200, shrunk);
    setup.connect("radarr", &radarr.url);
    setup.connect("sonarr", &sonarr.url);
    setup.record([
        moved(ArrApp::Radarr, 1, "Same", 10 * GIB),
        moved(ArrApp::Radarr, 2, "Bigger", 10 * GIB),
        moved(ArrApp::Sonarr, 3, "Smaller", 10 * GIB),
        moved(ArrApp::Radarr, 4, "Deleted", 10 * GIB),
        moved(ArrApp::Radarr, 5, "Unreachable", 10 * GIB),
    ]);
    let site = setup.sign_in();

    let page = site.verify("quick");
    assert_has(&page, &["1 match, 2 mismatched", "quick check", "finished"]);
    assert_lacks(&page, &["Radarr/Sonarr reports"]);
    assert_has(row(&page, "Same"), &["match</span>", "10.0 GB"]);
    assert_has(
        row(&page, "Bigger"),
        &["grew</span>", "12.0 GB", ">larger than when moved"],
    );
    assert_has(
        row(&page, "Smaller"),
        &["shrank</span>", "5.0 GB", ">smaller than when moved"],
    );
    assert_has(
        row(&page, "Deleted"),
        &["unknown</span>", "no longer found in radarr"],
    );
    assert_has(row(&page, "Unreachable"), &["error: ", "500"]);

    let partial = text(&site.get("/history/verify/status/partial"));
    assert!(
        partial.trim().starts_with("<div id=\"verify-status\""),
        "{partial}"
    );
}

/// A complete check has the app rescan, then goes by the media files on disk, not the
/// artwork beside them, and not what the app says.
#[test]
fn a_complete_check_counts_the_files_on_disk() {
    let setup = Setup::new();
    let file = |path: &str, size: u64| {
        let path = setup.at(path);
        std::fs::create_dir_all(Path::new(&path).parent().unwrap()).unwrap();
        std::fs::File::create(path).unwrap().set_len(size).unwrap();
    };
    file("Movie A/Movie A.mkv", 3 << 30);
    file("Movie A/poster.jpg", 1 << 30);
    file("Show A/Season 01/S01E01.MP4", 2 << 30);
    file("Upgraded/S01E01.mkv", 4 << 30);
    let item = |id: i64, folder: &str, size: i64| -> Value {
        let statistics = json!({ "sizeOnDisk": size });
        json!({ "id": id, "path": setup.at(folder), "sizeOnDisk": size, "statistics": statistics })
    };
    let movies = [item(1, "Movie A", GIB), item(2, "gone", 5)];
    let shows = [item(3, "Show A", 2 * GIB), item(4, "Upgraded", 2 * GIB)];
    let radarr = Fake::new(move |request| match request.path.as_str() {
        "/api/v3/movie/1" => Reply::json(&movies[0]),
        "/api/v3/movie/2" => Reply::json(&movies[1]),
        _ => Reply::ok(r#"{"id": 7, "status": "completed"}"#),
    });
    let sonarr = Fake::new(move |request| match request.path.as_str() {
        "/api/v3/series/3" => Reply::json(&shows[0]),
        "/api/v3/series/4" => Reply::json(&shows[1]),
        _ => Reply::status(503, "busy"),
    });
    setup.connect("radarr", &radarr.url);
    setup.connect("sonarr", &sonarr.url);
    setup.record([
        moved(ArrApp::Radarr, 1, "Movie A", 3 * GIB),
        moved(ArrApp::Radarr, 2, "Vanished", 5),
        moved(ArrApp::Sonarr, 3, "Show A", 2 * GIB),
        moved(ArrApp::Sonarr, 4, "Upgraded", 2 * GIB),
    ]);

    let page = setup.sign_in().verify("complete");
    assert_has(
        &page,
        &[
            "2 match, 1 mismatched",
            "complete check",
            "Radarr/Sonarr reports",
        ],
    );
    let movie = row(&page, "Movie A");
    assert_has(
        movie,
        &["match</span>", "<td>3.0 GB</td>\n  <td>1.0 GB</td>"],
    );
    assert_lacks(movie, &["class=\"muted\""]);
    assert_has(
        row(&page, "Show A"),
        &[
            "match</span>",
            "rescan request failed",
            "checked the files on disk anyway</div>",
        ],
    );
    // There are two things to say about this one.
    let upgraded = row(&page, "Upgraded");
    assert_has(
        upgraded,
        &["rescan request failed", "anyway - larger than when moved"],
    );
    assert_has(row(&page, "Vanished"), &["error: walking "]);
    assert_eq!(radarr.requests_to("/api/v3/command").len(), 2);
}

/// Moves outlive the connection they were made through.
#[test]
fn a_disconnected_app_isnt_a_missing_item() {
    let setup = Setup::new();
    setup.record([
        moved(ArrApp::Radarr, 1, "Movie A", 1),
        moved(ArrApp::Sonarr, 2, "Show A", 1),
    ]);
    let page = setup.sign_in().verify("quick");
    assert_has(row(&page, "Movie A"), &["error: radarr is not configured"]);
    assert_has(row(&page, "Show A"), &["error: sonarr is not configured"]);
}

#[test]
fn one_check_runs_at_a_time() {
    let setup = Setup::new();
    let (answer, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    let radarr = Fake::new(move |_| {
        let _ = wait.lock().unwrap().recv();
        Reply::not_found()
    });
    setup.connect("radarr", &radarr.url);
    setup.record([moved(ArrApp::Radarr, 1, "Movie A", 1)]);
    let site = setup.sign_in();
    for _ in 0..2 {
        let response = site.post("/history/verify", &[("mode", "quick")]);
        assert_eq!(location(&response), "/history/verify/status");
        let page = site.page("/history/verify/status");
        assert_has(
            &page,
            &["checking...", "every 2s", "</svg> checking</span>"],
        );
    }
    drop(answer);
    let page = site.verify("quick");
    assert_has(&page, &["no longer found in radarr"]);
}
