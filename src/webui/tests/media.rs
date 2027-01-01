//! Choosing between media servers, and a library run with Plex.

use super::*;
use crate::config::MediaServer;
use crate::logging::capture;
use crate::testclients::{Plex, password};
use crate::time::Time;
use crate::webui::scheduler::Task;

const PICKER: &str = "/settings/connections/media-server";

impl Setup {
    /// The same as [`Setup::library`], with a Plex that has Radarr's movie.
    fn library_in_plex() -> (Setup, Radarr, Plex) {
        let (mut setup, radarr) = Setup::library();
        let (hot, cold) = (setup.at("hot"), setup.at("cold"));
        let plex = Plex::new(&[&hot, &cold]);
        plex.add(7, 1, &format!("{hot}/Movie A"));
        setup.config.media_server = MediaServer::Plex;
        let conn = Connection {
            api_key: password().into(),
            ..connection(&plex.server.url)
        };
        setup.connections.set("plex", conn).unwrap();
        env::testing::set("COLDARR_PLEX_RESOLVE_INTERVAL", "5ms");
        (setup, radarr, plex)
    }
}

/// Plex is asked to look in the folder a movie lands in, and keeps the item it had, so
/// there's nothing to restore afterwards.
#[test]
fn plex_follows_a_run() {
    let (setup, radarr, plex) = Setup::library_in_plex();
    let landed = format!("{}/Movie A", setup.at("cold"));
    let site = setup.sign_in();
    site.apply(true);
    assert_eq!(radarr.moves().len(), 1);
    let scans = [1, 2].map(|library| format!("{library} {landed}"));
    assert_eq!(plex.state().scans, scans);
    assert_eq!(plex.state().items[&7].1, landed);
    for trouble in [
        "update after apply failed",
        "user-data restore after apply failed",
    ] {
        assert!(!capture::contains(trouble), "{trouble}");
    }
}

#[test]
fn a_favorite_in_plex_stays_where_it_is() {
    let (setup, _radarr, plex) = Setup::library_in_plex();
    let movie = plex.state().item(7, false);
    plex.state().collections = vec![(1, "Favorites", vec![movie])];
    let site = setup.sign_in();
    let inventory = site.server.engine().unwrap();
    let inventory = inventory.build_inventory(Time::now()).unwrap();
    assert_eq!(
        inventory.items[0].eval.first_reason(),
        "in Plex's Favorites collection"
    );
}

#[test]
fn the_media_server_is_picked_on_the_connections_page() {
    let (mut setup, _radarr, _plex) = Setup::library_in_plex();
    setup.connections.delete("plex").unwrap();
    setup.config.media_server = MediaServer::default();
    setup.connect("jellyfin", "http://jellyfin:8096");
    let site = setup.sign_in();
    let page = site.page("/settings/connections");
    assert_has(
        &page,
        &[
            "<option value=\"jellyfin\" selected>Jellyfin</option>",
            "<option value=\"plex\" >Plex</option>",
            r#"action="/settings/connections/jellyfin""#,
        ],
    );
    // It's in the way until it's picked.
    assert_lacks(
        &page,
        &[r#"action="/settings/connections/plex""#, "not in use"],
    );

    let page = site.submit(PICKER, &[("server", "plex")]);
    assert_has(
        &page,
        &[
            "Media server set to Plex.",
            "<option value=\"plex\" selected>Plex</option>",
            r#"action="/settings/connections/plex""#,
            r#"placeholder="http://plex:32400""#,
            r#"<label for="key-plex">Token</label>"#,
            "a Plex collection named Favorites",
            // It's still connected.
            r#"action="/settings/connections/jellyfin""#,
            "not in use",
            "Coldarr works with Plex, not this server.",
        ],
    );
    assert_eq!(site.server.config().media_server, MediaServer::Plex);
    let saved = std::fs::read_to_string(site.at("coldarr.yaml")).unwrap();
    assert!(saved.contains("media_server: plex"), "{saved}");
    assert_has(&site.page("/"), &["Plex"]);
    assert_lacks(&site.page("/"), &["Jellyfin"]);

    let page = site.submit(PICKER, &[("server", "emby")]);
    assert_has(&page, &["unknown media server"]);
    assert_eq!(site.server.config().media_server, MediaServer::Plex);
}

#[test]
fn plex_is_connected_with_a_token() {
    let plex = Plex::new(&["/hot"]);
    let mut setup = Setup::new();
    setup.config.media_server = MediaServer::Plex;
    let site = setup.sign_in();
    let at = |rest: &str| format!("/settings/connections/plex{rest}");
    let url = ("url", plex.server.url.as_str());

    let page = site.submit(&at("/test"), &[url]);
    assert_has(&page, &["URL and token are required to test"]);
    let page = site.submit(&at("/test"), &[url, ("api_key", &password()[1..])]);
    assert_has(&page, &["Plex rejected the token"]);
    let page = site.submit(&at("/test"), &[url, ("api_key", password())]);
    assert_has(&page, &["Connected - version 1.43.6.11212"]);

    assert_has(&site.submit(&at(""), &[url]), &["The token is required"]);
    let page = site.submit(&at(""), &[url, ("api_key", password())]);
    assert_has(&page, &["plex connection saved."]);
    assert!(!page.contains(password()), "the token is on the page");
    let stored = site.server.connections.get("plex").unwrap();
    assert!(stored.enabled && stored.api_key == password());

    // A saved token only ever goes where it was saved for.
    let page = site.submit(&at("/test"), &[("url", "http://elsewhere:32400")]);
    assert_has(&page, &["Enter the token again for this URL"]);

    env::testing::set("PLEX_TOKEN", password());
    let page = site.page("/settings/connections");
    assert_has(&page, &["<code>PLEX_URL</code> / <code>PLEX_TOKEN</code>"]);
    assert!(!page.contains(password()), "the token is on the page");
}

/// Links are built from what was looked up in the server that's in use.
#[test]
fn links_go_to_plex() {
    let (setup, _radarr, plex) = Setup::library_in_plex();
    let site = setup.sign_in();
    let engine = site.server.engine().unwrap();
    site.server
        .refresh(Task::RefreshLinks, &engine, Time::now())
        .unwrap();
    let link = format!(
        "{}/web/index.html#!/server/plex-1/details?key=%2Flibrary%2Fmetadata%2F7",
        plex.server.url
    );
    assert_has(&site.page("/plan"), &[&link]);
    site.submit(PICKER, &[("server", "jellyfin")]);
    assert_lacks(&site.page("/plan"), &[&link, "details?id="]);
}

/// Restoring user data is for Jellyfin alone. Whether it's on is kept for when that's picked
/// again.
#[test]
fn only_jellyfin_has_a_restore() {
    let mut setup = Setup::new();
    setup.config.media_server = MediaServer::Plex;
    setup.config.scheduler.start_userdata_restore_after_move = true;
    let site = setup.sign_in();
    let form = [
        ("enabled", "on"),
        ("unit", "daily"),
        ("every", "1"),
        ("at", "03:00"),
    ];
    let page = site.submit("/settings/scheduler/run_plan", &form);
    assert_has(&page, &["Schedule saved."]);
    assert_lacks(&page, &["start_userdata_restore_after_move"]);
    let config = site.server.config();
    assert!(config.scheduler.run_plan.enabled);
    assert!(config.scheduler.start_userdata_restore_after_move);
}
