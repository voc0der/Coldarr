//! Deluge and Transmission in qBittorrent's place.

use super::*;
use crate::config::{DownloadClient, RemovalConfig, RemovalMode, SeedingConfig};
use crate::testclients::{Deluge, Moves, Transmission};
use crate::time::Time;
use crate::webui::scheduler::Task;

const PICKER: &str = "/settings/connections/download-client";

impl Setup {
    /// The same as [`Setup::downloads`], with another client. Downloads that have seeded for
    /// a day are removed, once their trackers are known.
    fn downloads_in(client: DownloadClient, url: &str, password: &str) -> (Setup, Radarr) {
        let (mut setup, _, radarr) = Setup::downloads();
        setup.connections.delete("qbittorrent").unwrap();
        setup.config.torrents.client = client;
        setup.config.torrents.seeding = SeedingConfig {
            min_seed_days: 1,
            grace_days: Some(0),
            ..SeedingConfig::default()
        };
        setup.config.torrents.removal = RemovalConfig {
            mode: RemovalMode::Remove,
            ..RemovalConfig::default()
        };
        let conn = Connection {
            url: url.into(),
            password: password.into(),
            ..Connection::default()
        };
        setup.connections.set(client.app(), conn).unwrap();
        (setup, radarr)
    }
}

fn exists(path: &str) -> bool {
    std::fs::exists(path).unwrap()
}

/// What every client gets the same way: a cross-seeded movie Radarr has imported and a
/// download nothing imports are moved, then labeled; one that isn't imported stays. Then,
/// done seeding, they're removed with their files.
#[track_caller]
fn check_a_run(site: &Site, name: &str) {
    let (ssd, seed) = (site.at("ssd"), site.at("seed"));
    let page = site.page("/downloads");
    assert_has(
        &page,
        &[
            "Linux.ISO",
            "+1 cross-seed",
            "Radarr hasn&#39;t imported it yet",
            &format!("Coldarr will ask {name} to move 2 download(s)"),
        ],
    );
    site.post("/downloads/apply", &[]);
    site.wait_for_downloads();
    let page = site.page("/downloads");
    assert_has(&page, &["2 moved, 0 failed", "Nothing to move"]);
    for moved in ["Linux.ISO", "Movie.2020"] {
        assert!(exists(&format!("{seed}/{moved}/data.bin")), "{moved}");
        assert!(!exists(&format!("{ssd}/{moved}")), "{moved}");
    }
    assert!(exists(&format!("{ssd}/Not.Imported/data.bin")));
    assert_has(&site.page("/"), &[name]);

    // Nothing the client has is an orphan.
    let leftover = site.at("seed/Leftover");
    std::fs::create_dir(&leftover).unwrap();
    let page = site.submit("/settings/orphans/scan", &[]);
    assert_has(&page, &[&leftover, "1 item(s)"]);

    site.server.refresh_now(Task::ScanTrackers).unwrap();
    let hosts = site.page("/settings/downloads");
    assert_has(&hosts, &[r#"<option value="tracker.example.org">"#]);
    assert_lacks(&hosts, &["PASSKEY", "Automatic Torrent Management"]);
    site.server.run_scheduled(Task::ExpireSeeds, Time::now());
    for gone in ["Linux.ISO", "Movie.2020"] {
        assert!(!exists(&format!("{seed}/{gone}")), "{gone}");
    }
    assert!(exists(&format!("{ssd}/Not.Imported/data.bin")));
}

#[test]
fn deluge_downloads_are_moved_labeled_and_removed() {
    let deluge = Deluge::new();
    let (setup, radarr) = Setup::downloads_in(DownloadClient::Deluge, &deluge.server.url, "secret");
    let (ssd, seed) = (setup.at("ssd"), setup.at("seed"));
    deluge.add("a1", "Linux.ISO", "manual", &ssd);
    deluge.add("b1", "Movie.2020", "movies", &ssd);
    deluge.add("b2", "Movie.2020", "manual", &ssd);
    deluge.add("c1", "Not.Imported", "movies", &ssd);
    deluge.add("d1", "Left.Alone", "", &ssd);
    deluge.state().labels = Some(vec!["manual".into(), "movies".into()]);
    radarr.state().imported.insert("b1".into());
    let site = setup.sign_in();
    check_a_run(&site, "Deluge");

    // Those that share files go in one request, and each gets its label after it lands.
    let mut moves = deluge.asked("core.move_storage");
    moves.sort_by_key(|params| params[0].to_string());
    let want = [
        serde_json::json!([["a1"], seed]),
        serde_json::json!([["b1", "b2"], seed]),
    ];
    assert_eq!(moves, want);
    assert_eq!(deluge.asked("label.add").len(), 1);
    assert_eq!(deluge.asked("label.set_torrent").len(), 3);
    let state = deluge.state();
    assert_eq!(state.torrents.keys().collect::<Vec<_>>(), ["c1", "d1"]);
    assert_eq!(state.torrents["c1"]["label"], "movies");
}

#[test]
fn transmission_downloads_are_moved_labeled_and_removed() {
    let transmission = Transmission::new();
    let url = &transmission.server.url;
    let (setup, radarr) = Setup::downloads_in(DownloadClient::Transmission, url, "");
    let (ssd, seed) = (setup.at("ssd"), setup.at("seed"));
    transmission.add("a1", "Linux.ISO", &["manual"], &ssd);
    transmission.add("b1", "Movie.2020", &["movies"], &ssd);
    transmission.add("b2", "Movie.2020", &["manual"], &ssd);
    transmission.add("c1", "Not.Imported", &["movies"], &ssd);
    transmission.add("d1", "Left.Alone", &[], &ssd);
    radarr.state().imported.insert("b1".into());
    let site = setup.sign_in();
    check_a_run(&site, "Transmission");

    let moves = transmission.asked("torrent-set-location").into_iter();
    let mut moves: Vec<_> = moves
        .map(|m| (m["ids"].to_string(), m["location"].clone()))
        .collect();
    moves.sort_by_key(|(ids, _)| ids.clone());
    let want = [r#"["a1"]"#, r#"["b1","b2"]"#].map(|ids| (ids.to_string(), seed.clone().into()));
    assert_eq!(moves, want);
    // The labels they had are still there.
    let mut labels = transmission.asked("torrent-set");
    labels.sort_by_key(|set| set["ids"].to_string());
    assert_eq!(labels.len(), 3);
    assert_eq!(labels[1]["labels"], serde_json::json!(["movies", "seed"]));
    assert!(transmission.torrent("b1").is_null());
    assert!(!transmission.torrent("c1").is_null());
}

/// A download already on seed storage only gets the label. In Transmission that's one more,
/// so nothing it already has is called replaced.
#[test]
fn a_download_can_need_only_one_more_label() {
    let transmission = Transmission::new();
    let url = &transmission.server.url;
    let (setup, _radarr) = Setup::downloads_in(DownloadClient::Transmission, url, "");
    let seed = setup.at("seed");
    transmission.add("a1", "Parked.ISO", &["manual", "iso"], &seed);
    transmission.add("a2", "Labeled.ISO", &["manual", "seed"], &seed);
    let site = setup.sign_in();
    let page = site.page("/downloads");
    assert_has(&page, &["Relabel only", "manual, iso", "and relabel 1."]);
    site.post("/downloads/apply", &[]);
    site.wait_for_downloads();
    assert_eq!(
        transmission.torrent("a1")["labels"],
        serde_json::json!(["manual", "iso", "seed"])
    );
    assert_has(&site.page("/downloads"), &["&#34;seed&#34; added"]);
}

/// Neither says anything when it can't start a move, so the run has to notice.
#[test]
fn a_move_that_never_starts_is_a_failed_one() {
    let (deluge, transmission) = (Deluge::new(), Transmission::new());
    deluge.state().moves = Moves::NeverStart;
    transmission.state().moves = Moves::NeverStart;
    for (client, url, password) in [
        (DownloadClient::Deluge, &deluge.server.url, "secret"),
        (DownloadClient::Transmission, &transmission.server.url, ""),
    ] {
        let (setup, _radarr) = Setup::downloads_in(client, url, password);
        let ssd = setup.at("ssd");
        deluge.add("a1", "Linux.ISO", "manual", &ssd);
        transmission.state().torrents.clear();
        transmission.add("a1", "Linux.ISO", &["manual"], &ssd);
        let site = setup.sign_in();
        site.post("/downloads/apply", &[]);
        site.wait_for_downloads();
        let name = client.title();
        assert_has(
            &site.page("/downloads"),
            &[
                "0 moved, 1 failed",
                &format!("{name}: it didn&#39;t move Linux.ISO to"),
            ],
        );
    }
    assert!(deluge.asked("label.set_torrent").is_empty());
    assert!(transmission.asked("torrent-set").is_empty());
}

#[test]
fn the_download_client_is_picked_on_the_connections_page() {
    let (setup, _qbit, _radarr) = Setup::downloads();
    let site = setup.sign_in();
    let page = site.page("/settings/connections");
    assert_has(
        &page,
        &[
            "<option value=\"qbittorrent\" selected>qBittorrent</option>",
            "<option value=\"deluge\" >Deluge</option>",
            r#"action="/settings/connections/qbittorrent""#,
        ],
    );
    // The others are in the way until they're picked.
    assert_lacks(
        &page,
        &[
            r#"action="/settings/connections/deluge""#,
            r#"action="/settings/connections/transmission""#,
            "not in use",
        ],
    );

    let page = site.submit(PICKER, &[("client", "deluge")]);
    assert_has(
        &page,
        &[
            "Download client set to Deluge.",
            "<option value=\"deluge\" selected>Deluge</option>",
            r#"action="/settings/connections/deluge""#,
            r#"placeholder="http://deluge:8112""#,
            "Label plugin",
            // It's still connected.
            r#"action="/settings/connections/qbittorrent""#,
            "not in use",
            "Coldarr works with Deluge's downloads, not this client's.",
        ],
    );
    assert_lacks(
        &page,
        &[r#"id="key-deluge""#, r#"id="user-deluge""#, "/downloads\""],
    );
    let client = || site.server.config().torrents.client;
    assert_eq!(client(), DownloadClient::Deluge);
    let saved = std::fs::read_to_string(site.at("coldarr.yaml")).unwrap();
    assert!(saved.contains("client: deluge"), "{saved}");
    let needs = "ownload tiering needs Deluge connected";
    assert_has(&site.page("/downloads"), &[needs]);

    let page = site.submit(PICKER, &[("client", "transmission")]);
    assert_has(
        &page,
        &[
            r#"placeholder="http://transmission:9091""#,
            r#"id="user-transmission""#,
            "Transmission 3.00 or later",
        ],
    );
    assert_lacks(&page, &[r#"id="key-transmission""#, "connections/deluge\""]);

    assert_has(
        &site.submit(PICKER, &[("client", "utorrent")]),
        &["unknown download client"],
    );
    // A seed label the client can't have is for someone to change first.
    site.configure(|config| config.torrents.seed_label = "Seed Box".into());
    assert_has(
        &site.submit(PICKER, &[("client", "deluge")]),
        &["Deluge&#39;s labels can only have lower-case letters"],
    );
    assert_eq!(client(), DownloadClient::Transmission);
}

#[test]
fn each_client_signs_in_its_own_way() {
    let (deluge, transmission) = (Deluge::new(), Transmission::new());
    transmission.state().login = "Basic YWRtaW46c2VjcmV0";
    let site = Setup::new().sign_in();
    let at = |app: &str, rest: &str| format!("/settings/connections/{app}{rest}");
    let stored = |app: &str| site.server.connections.get(app).unwrap();

    // Deluge has a password alone.
    site.submit(PICKER, &[("client", "deluge")]);
    let url = ("url", deluge.server.url.as_str());
    let test = |form: &[(&str, &str)]| site.submit(&at("deluge", "/test"), form);
    assert_has(
        &test(&[url, ("password", "nope")]),
        &["it rejected the password"],
    );
    assert_has(
        &test(&[url, ("password", "secret")]),
        &["Connected - version 2.1.1"],
    );
    let page = site.submit(&at("deluge", ""), &[url, ("password", "secret")]);
    assert_has(&page, &["deluge connection saved.", "(unchanged - "]);
    assert_lacks(&page, &["value=\"secret\""]);
    assert_eq!(stored("deluge").password, "secret");
    // It stays when left blank, but is never sent anywhere else.
    site.submit(&at("deluge", ""), &[url, ("password", "")]);
    assert_eq!(stored("deluge").password, "secret");
    assert_has(&test(&[]), &["Connected"]);
    let elsewhere = ("url", "http://elsewhere:8112");
    for target in [at("deluge", ""), at("deluge", "/test")] {
        let page = site.submit(&target, &[elsewhere]);
        assert_has(&page, &["Enter the password again for this URL"]);
    }
    deluge.state().labels = None;
    assert_has(&test(&[]), &["its Label plugin is off"]);

    // Transmission has a login, if it's set to ask for one.
    site.submit(PICKER, &[("client", "transmission")]);
    let url = ("url", transmission.server.url.as_str());
    let test = |form: &[(&str, &str)]| site.submit(&at("transmission", "/test"), form);
    assert_has(&test(&[url]), &["it needs a login"]);
    let login = [url, ("username", "admin"), ("password", "secret")];
    assert_has(&test(&login), &["Connected - version 4.0.6"]);
    site.submit(&at("transmission", ""), &login);
    let saved = stored("transmission");
    assert_eq!((&*saved.username, &*saved.password), ("admin", "secret"));
    let page = site.submit(&at("transmission", ""), &[url, ("username", "")]);
    assert_has(&page, &["transmission connection saved."]);
    assert!(stored("transmission").password.is_empty());
}

#[test]
fn connections_from_the_environment_show_what_they_have() {
    env::testing::set("DELUGE_URL", "http://deluge:8112");
    env::testing::set("TRANSMISSION_URL", "http://transmission:9091");
    env::testing::set("TRANSMISSION_USERNAME", "admin");
    let mut setup = Setup::new();
    setup.config.torrents.client = DownloadClient::Deluge;
    let site = setup.sign_in();
    let page = site.page("/settings/connections");
    let card = |app: &str| {
        let (_, card) = page.split_once(&format!("margin-top:0\">{app}")).unwrap();
        let end = card.find("<h2").unwrap_or(card.len());
        &card[..end]
    };
    assert_has(
        card("deluge"),
        &[
            "<code>DELUGE_URL</code> / <code>DELUGE_PASSWORD</code> environment",
            "Password: ",
            "not set",
        ],
    );
    assert_lacks(card("deluge"), &["Login:", "API key:"]);
    assert_has(
        card("transmission"),
        &["not in use", "Login: <span class=\"mono\">admin</span>"],
    );
    assert_lacks(card("transmission"), &["API key:", "Password:"]);
    assert_has(&page, &["href=\"/downloads\""]);
    env::testing::set("DELUGE_PASSWORD", "secret");
    assert_lacks(&site.page("/settings/connections"), &["secret"]);
}

/// The settings speak of what the client has, and leave alone what only qBittorrent does.
#[test]
fn the_download_settings_suit_the_client() {
    let deluge = Deluge::new();
    let (mut setup, _radarr) =
        Setup::downloads_in(DownloadClient::Deluge, &deluge.server.url, "secret");
    setup.config.torrents.allow_disabling_auto_tmm = true;
    let site = setup.sign_in();
    deluge.state().labels = Some(vec!["movies".into(), "tv".into()]);
    let page = site.page("/settings/downloads");
    assert_has(
        &page,
        &[
            "How Coldarr treats Deluge's downloads",
            "each of Deluge's labels",
            "<td>label</td>",
            r#"<option value="tv">"#,
            "in place of the one it has",
            "not in Deluge now",
        ],
    );
    assert_lacks(&page, &["qBittorrent", "allow_disabling_auto_tmm"]);
    let form = [("settle_days", "2"), ("seed_label", "done")];
    site.submit("/settings/downloads/moving", &form);
    let saved = site.server.config().torrents.clone();
    assert_eq!((saved.settle_days, &*saved.seed_label), (2, "done"));
    assert!(saved.allow_disabling_auto_tmm);
    let form = [("settle_days", "2"), ("seed_label", "All Done")];
    assert_has(
        &site.submit("/settings/downloads/moving", &form),
        &["Deluge&#39;s labels can only have"],
    );

    deluge.state().labels = Some(Vec::new());
    site.configure(|config| config.torrents.labels.clear());
    assert_has(
        &site.page("/settings/downloads"),
        &["Once Deluge has labels, they're listed here"],
    );
    site.configure(|config| config.torrents.client = DownloadClient::Transmission);
    assert_has(
        &site.page("/settings/downloads"),
        &["next to any it has", "Transmission isn&#39;t connected"],
    );
    let form = site.page("/settings/tiers/new");
    assert_lacks(&form, &["qBittorrent"]);
}

/// Another client's downloads can be in the same folders, so as long as it's connected they
/// aren't orphans - but on its own it's no substitute for the one in use.
#[test]
fn another_connected_client_counts_when_looking_for_orphans() {
    let deluge = Deluge::new();
    let (mut setup, qbit, _radarr) = Setup::downloads();
    setup.config.tiers[0].allow_deletes = true;
    let login = Connection {
        url: deluge.server.url.clone(),
        password: "secret".into(),
        ..Connection::default()
    };
    setup.connections.set("deluge", login).unwrap();
    let ssd = setup.at("ssd");
    qbit.add(fakes::finished("a1", "Ours", "manual", &ssd));
    deluge.add("b1", "Theirs", "", &ssd);
    std::fs::create_dir(format!("{ssd}/Leftover")).unwrap();
    let site = setup.sign_in();
    let page = site.submit("/settings/orphans/scan", &[]);
    assert_has(&page, &["ssd/Leftover", "1 item(s)"]);
    assert_lacks(&page, &["ssd/Ours", "ssd/Theirs"]);

    // It has since taken up what was left over.
    deluge.add("b2", "Leftover", "", &ssd);
    let path = format!("{ssd}/Leftover");
    let page = site.submit("/settings/orphans/delete", &[("path", &path)]);
    assert_has(&page, &["is in use now"]);
    assert!(exists(&path));

    site.server.connections.delete("qbittorrent").unwrap();
    let page = site.submit("/settings/orphans/delete", &[("path", &path)]);
    assert_has(&page, &["qBittorrent isn&#39;t connected"]);
    let page = site.submit("/settings/orphans/scan", &[]);
    assert_has(&page, &["skipping", "qBittorrent isn&#39;t connected"]);
}
