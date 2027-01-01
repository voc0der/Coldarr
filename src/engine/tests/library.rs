use std::time::Duration;

use super::*;
use crate::env::testing;
use crate::testclients::{Plex, password};

fn movie(id: i64, title: &str, root: &str) -> Value {
    json!({
        "id": id, "title": title, "path": format!("{root}/{title}"), "rootFolderPath": root,
        "hasFile": true, "monitored": true, "added": "2020-01-01T00:00:00Z",
        "sizeOnDisk": 5_000_000, "status": "released",
    })
}

/// Radarr or Sonarr with these items, whose cutoffs are all unmet.
fn arr(items: Vec<Value>) -> Server {
    Server::new(move |request| match request.path.as_str() {
        "/api/v3/movie" | "/api/v3/series" => Reply::json(&json!(items)),
        "/api/v3/queue" => Reply::ok(r#"{"records": []}"#),
        "/api/v3/wanted/cutoff" => {
            let ids = items
                .iter()
                .map(|m| json!({ "id": m["id"], "seriesId": m["id"] }));
            let records: Vec<Value> = ids.collect();
            Reply::json(&json!({ "totalRecords": records.len(), "records": records }))
        }
        _ => Reply::ok("[]"),
    })
}

#[test]
fn an_inventory_is_items_and_storage() {
    let mut setup = Setup::new();
    let hot = setup.tier("hot", TierDomain::Library, TierRole::Hot).paths[0].clone();
    setup.config.tiers[0].paths.push("/does/not/exist".into());
    let radarr = arr(vec![movie(1, "Movie A", &hot)]);
    setup.connect("radarr", &radarr.url);

    let inventory = setup.engine().build_inventory(Time::now()).unwrap();
    assert!(inventory.storage.get(&hot).unwrap().usage.is_ok());
    // One bad path doesn't fail the build.
    let missing = inventory.storage.get("/does/not/exist").unwrap();
    assert!(missing.usage.is_err() && missing.device_id.is_none());
    assert_eq!(inventory.items.len(), 1);
    assert_eq!(inventory.items[0].item.title, "Movie A");
    assert!(!inventory.items[0].item.quality_cutoff_not_met);

    // An operator gets told that quality-cutoff protection is inactive until they
    // enable or run its scan, rather than it silently doing nothing.
    assert_eq!(inventory.warnings.len(), 1);
    assert!(inventory.warnings[0].contains("never been scanned"));
    // That's never done live: the endpoint is slow enough on real libraries that asking
    // it on every page load has caused an outage before.
    assert!(radarr.requests_to("/api/v3/wanted/cutoff").is_empty());
}

#[test]
fn cutoffs_come_from_the_cache() {
    let setup = Setup::new();
    let radarr = arr(vec![movie(1, "Movie A", "/hot")]);
    let sonarr = arr(vec![movie(7, "Show A", "/hot")]);
    setup.connect("radarr", &radarr.url);
    setup.connect("sonarr", &sonarr.url);
    let engine = setup.engine();
    engine
        .cutoffs
        .refresh(engine.radarr.as_deref(), engine.sonarr.as_deref())
        .unwrap();

    let inventory = engine.build_inventory(Time::now()).unwrap();
    let apps: Vec<&str> = inventory
        .items
        .iter()
        .map(|i| i.item.arr_app.as_str())
        .collect();
    assert_eq!(apps, ["radarr", "sonarr"]);
    assert!(
        inventory
            .items
            .iter()
            .all(|i| i.item.quality_cutoff_not_met)
    );
    assert!(inventory.warnings.is_empty(), "{:?}", inventory.warnings);
}

#[test]
fn an_unreadable_library_fails_the_inventory() {
    let failing = Server::fixed(500, "boom");
    for (app, want) in [
        ("radarr", "fetching movies from radarr: "),
        ("sonarr", "fetching series from sonarr: "),
        ("jellyfin", "fetching favorites from Jellyfin: "),
    ] {
        let setup = Setup::new();
        setup.connect(app, &failing.url);
        let err = error(setup.engine().build_inventory(Time::now()));
        assert!(err.starts_with(want), "{err}");
        // Nothing may be planned without knowing which items must stay.
        let refused = "; refusing to continue because favorite protection could not be established";
        assert_eq!(err.ends_with(refused), app == "jellyfin", "{err}");
    }
}

/// Jellyfin reports a movie's path as the video file itself, one level inside the folder
/// Radarr manages.
#[test]
fn jellyfin_favorites_are_marked() {
    let setup = Setup::new();
    let radarr = arr(vec![
        movie(1, "Movie A", "/hot"),
        movie(2, "Movie B", "/hot"),
    ]);
    setup.connect("radarr", &radarr.url);
    let jellyfin = Server::new(|request| match request.path.as_str() {
        "/Users" => Reply::ok(r#"[{"Id": "u1"}]"#),
        _ => Reply::ok(
            r#"{"Items": [{"Id": "j1", "Path": "/hot/Movie A/Movie A.mkv", "Type": "Movie"}]}"#,
        ),
    });
    setup.connect("jellyfin", &jellyfin.url);
    let inventory = setup.engine().build_inventory(Time::now()).unwrap();
    let favorites: Vec<_> = inventory.items.iter().map(|i| i.item.favorite).collect();
    assert_eq!(favorites, [Some(MediaServer::Jellyfin), None]);
}

/// With both connected, favorites are only read from the media server that's picked.
#[test]
fn plex_favorites_are_marked() {
    let mut setup = Setup::new();
    let radarr = arr(vec![
        movie(1, "Movie A", "/hot"),
        movie(2, "Movie B", "/hot"),
    ]);
    setup.connect("radarr", &radarr.url);
    setup.connect("jellyfin", &Server::unreachable());
    let plex = Plex::new(&["/hot"]);
    plex.add(2, 1, "/hot/Movie B");
    let favorite = plex.state().item(2, false);
    plex.state().collections = vec![(1, "Favorites", vec![favorite])];
    let conn = Connection {
        url: plex.server.url.clone(),
        api_key: password().into(),
        enabled: true,
        ..Connection::default()
    };
    setup.connections.set("plex", conn).unwrap();
    setup.config.media_server = MediaServer::Plex;
    let inventory = setup.engine().build_inventory(Time::now()).unwrap();
    let favorites: Vec<_> = inventory.items.iter().map(|i| i.item.favorite).collect();
    assert_eq!(favorites, [None, Some(MediaServer::Plex)]);
}

/// Downloads tiers are qBittorrent's, so the library plan neither moves anything onto seed
/// storage, however much room it has, nor treats a download drive as hot storage to move
/// things off - and doesn't warn about their paths either.
#[test]
fn a_plan_moves_library_items_between_library_tiers() {
    let mut setup = Setup::new();
    let hot = setup.tier("hot", TierDomain::Library, TierRole::Hot).paths[0].clone();
    let cold = setup
        .tier("cold", TierDomain::Library, TierRole::Cold)
        .paths[0]
        .clone();
    let ssd = setup.tier("ssd", TierDomain::Downloads, TierRole::Hot);
    ssd.paths.push("/missing".into());
    let ssd = ssd.paths[0].clone();
    let seed = setup
        .tier("seed", TierDomain::Downloads, TierRole::Cold)
        .paths[0]
        .clone();
    let radarr = arr(vec![movie(1, "Movie A", &hot), movie(2, "Movie B", &ssd)]);
    setup.connect("radarr", &radarr.url);

    let engine = setup.engine();
    let inventory = engine.build_inventory(Time::now()).unwrap();
    assert!(
        inventory.storage.get(&seed).is_some(),
        "still checked and measured"
    );
    let plan = engine.build_plan(&inventory, Time::now());
    assert_eq!(plan.entries.len(), 1);
    let entry = &plan.entries[0];
    assert_eq!(
        (entry.item.title.as_str(), entry.to_tier.as_str()),
        ("Movie A", "cold")
    );
    assert_eq!(entry.to_path, cold);
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

/// The library plan holds back what qBittorrent is still due to write to a tier's disk, and
/// says so; qBittorrent being unreachable is only a warning there, since every plan and
/// apply already refuses through `moves_in_flight`.
#[test]
fn space_is_held_back_for_downloads_in_progress() {
    let mut setup = Setup::new();
    let hot = setup.tier("hot", TierDomain::Library, TierRole::Hot).paths[0].clone();
    let partial = setup.folder("hot/downloads/Partial");
    let qbit = Server::new(move |_| {
        Reply::json(&json!([{
            "hash": "a", "name": "Partial", "state": "downloading", "content_path": partial,
            "save_path": paths::dir(&partial), "amount_left": 2_i64 << 30, "progress": 0.1,
        }]))
    });
    setup.connect("qbittorrent", &qbit.url);
    let engine = setup.engine();
    let inventory = engine.build_inventory(Time::now()).unwrap();
    assert!(inventory.warnings.is_empty(), "{:?}", inventory.warnings);
    let plan = engine.build_plan(&inventory, Time::now());
    let note = format!("2.0 GB is held back on {hot} for downloads still in progress");
    assert!(
        plan.warnings.len() == 1 && plan.warnings[0].starts_with(&note),
        "{:?}",
        plan.warnings
    );
    let measured = &inventory.storage.usable_usage()[&hot];
    assert_eq!(
        plan.final_usage[&hot].used_bytes,
        measured.used_bytes + (2 << 30)
    );

    setup.connect("qbittorrent", &Server::unreachable());
    let inventory = setup.engine().build_inventory(Time::now()).unwrap();
    assert!(inventory.warnings[0].starts_with("Couldn't read qBittorrent's downloads"));
}

#[test]
fn uses_whatever_is_connected() {
    let setup = Setup::new();
    // The quality-cutoff cache lives next to the history file, not at a path of its own.
    let cutoffs = r#"{"radarr_unmet_ids": {"5": true}, "refreshed_at": "2026-01-02T03:04:05Z"}"#;
    fs::write(setup.at("config/coldarr-cutoffcache.json"), cutoffs).unwrap();
    // The web GUI builds an engine on a fresh install to render the empty dashboard.
    let engine = setup.engine();
    assert!(engine.radarr.is_none() && engine.sonarr.is_none() && engine.lidarr.is_none());
    assert!(engine.downloaders.is_empty() && engine.media_libraries.is_empty());
    assert!(engine.cutoffs.get().radarr_unmet_ids.contains(&5));

    for app in ["radarr", "sonarr", "lidarr", "jellyfin"] {
        setup.connect(app, "http://app.example");
    }
    // qBittorrent can be reachable with no credentials at all.
    let bare = Connection {
        url: "http://qbittorrent:8080".into(),
        ..Connection::default()
    };
    setup.connections.set("qbittorrent", bare.clone()).unwrap();
    let engine = setup.engine();
    assert!(engine.radarr.is_some() && engine.sonarr.is_some() && engine.lidarr.is_some());
    assert!(engine.downloader().is_some() && engine.media_library().is_some());

    // Saved, but switched off.
    let off = Connection {
        api_key: "key".into(),
        ..bare
    };
    setup.connections.set("jellyfin", off).unwrap();
    assert!(setup.engine().media_library().is_none());
}

#[test]
fn corrupt_state_is_an_error() {
    for (file, want) in [
        ("history.json", "parsing history"),
        ("coldarr-cutoffcache.json", "parsing quality-cutoff cache"),
        ("coldarr-imports.json", "parsing import cache"),
        ("coldarr-download-history.json", "parsing download history"),
        ("coldarr-trackers.json", "parsing tracker cache"),
    ] {
        let setup = Setup::new();
        fs::write(setup.at("config").to_string() + "/" + file, "{not json").unwrap();
        let err = error(Engine::new(
            Arc::new(setup.config.clone()),
            &setup.connections,
        ));
        assert!(err.contains(want), "{err}");
    }
}

/// Any tier path failing its check refuses every move, not just moves to or from that
/// drive, and the error names the tier so the operator knows which drive to go and look
/// at.
#[test]
fn one_dead_path_blocks_everything() {
    let mut setup = Setup::new();
    setup.tier("hot", TierDomain::Library, TierRole::Hot);
    let cold = setup
        .tier("sat1", TierDomain::Library, TierRole::Cold)
        .paths[0]
        .clone();
    let engine = setup.engine();
    engine.check_storage().unwrap();
    fs::remove_dir(cold).unwrap();
    let err = error(engine.check_storage());
    assert!(
        err.contains("refusing to move anything") && err.contains("- sat1: "),
        "{err}"
    );
}

#[test]
fn storage_can_be_looked_at_by_path() {
    let status = |tier: &str, role: TierRole, device_id: Option<u64>, usable: bool| PathStatus {
        tier: Tier {
            name: tier.into(),
            role,
            ..Tier::default()
        },
        path: String::new(),
        usage: if usable {
            Ok(Default::default())
        } else {
            Err("gone".into())
        },
        device_id,
    };
    let paths = [
        ("/hot", status("hot", TierRole::Hot, Some(1), true)),
        ("/cold1", status("cold", TierRole::Cold, Some(2), true)),
        ("/cold2", status("cold", TierRole::Cold, None, false)),
        ("/hot2", status("hot", TierRole::Hot, Some(1), true)),
        ("/unknown", status("hot", TierRole::Hot, None, true)),
    ];
    let paths = paths.map(|(path, status)| {
        let path = path.to_string();
        (path.clone(), PathStatus { path, ..status })
    });
    let storage = Storage(paths.into());

    // A path that failed its checks is absent, never assumed empty.
    assert!(
        storage
            .usable_usage()
            .keys()
            .eq(["/cold1", "/hot", "/hot2", "/unknown"])
    );
    assert_eq!(storage.tier_of("/cold1").unwrap().name, "cold");
    assert!(storage.tier_of("/elsewhere").is_none());
    assert!(storage.volume_of().keys().eq(["/cold1", "/hot", "/hot2"]));
    assert!(
        storage
            .cold_paths()
            .map(|s| s.path.as_str())
            .eq(["/cold1", "/cold2"])
    );
    assert_eq!(storage.shared_volume_paths("/hot"), ["/hot2"]);
    for alone in ["/cold1", "/unknown", "/elsewhere"] {
        assert!(storage.shared_volume_paths(alone).is_empty(), "{alone}");
    }
}

#[test]
fn moves_still_running_in_the_arr_apps_are_reported() {
    let commands = |name: &'static str, statuses: &'static [&'static str]| {
        Server::new(move |request| {
            assert_eq!(request.path, "/api/v3/command");
            let commands = statuses
                .iter()
                .map(|status| json!({ "name": name, "status": status }));
            Reply::json(&commands.collect())
        })
    };
    let idle = commands("MoveMovie", &["completed"]);
    let setup = Setup::new();
    assert_eq!(
        setup.engine().moves_in_flight().unwrap(),
        None,
        "nothing to ask"
    );
    setup.connect("radarr", &idle.url);
    setup.connect("sonarr", &idle.url);
    assert_eq!(setup.engine().moves_in_flight().unwrap(), None);

    let two = commands("MoveMovie", &["started", "queued"]);
    let one = commands("MoveSeries", &["started"]);
    setup.connect("radarr", &two.url);
    setup.connect("sonarr", &one.url);
    let detail = setup.engine().moves_in_flight().unwrap().unwrap();
    let want = "Radarr is still executing 2 move command(s); Sonarr is still executing 1 move command(s) - these keep running even across Coldarr restarts";
    assert!(detail.starts_with(want), "{detail}");

    // "Can't tell" must fail toward not moving anything.
    let failing = Server::fixed(500, "boom");
    for app in ["radarr", "sonarr"] {
        let setup = Setup::new();
        setup.connect("radarr", &idle.url);
        setup.connect("sonarr", &idle.url);
        setup.connect(app, &failing.url);
        let err = error(setup.engine().moves_in_flight());
        assert!(
            err.starts_with(&format!("checking {app} for in-flight moves: ")),
            "{err}"
        );
    }
}

#[test]
fn settle_timing_can_be_overridden() {
    let mut setup = Setup::new();
    let engine = setup.engine();
    let timing = |o: &mover::Options| {
        (
            o.settle_check_interval,
            o.settle_stable_checks,
            o.settle_max_wait,
        )
    };
    let default = timing(&mover::Options::default());
    assert_eq!(timing(&engine.move_options()), default);

    testing::set("COLDARR_SETTLE_CHECK_INTERVAL", "2s");
    testing::set("COLDARR_SETTLE_STABLE_CHECKS", "4");
    testing::set("COLDARR_SETTLE_MAX_WAIT", "90m");
    let want = (Duration::from_secs(2), 4, Duration::from_mins(90));
    assert_eq!(timing(&engine.move_options()), want);
    let downloads = engine.downloads_move_options();
    assert!(timing(&downloads) == want && downloads.serial);

    for unusable in ["not-a-number", "0", "-1"] {
        testing::set("COLDARR_SETTLE_CHECK_INTERVAL", unusable);
        testing::set("COLDARR_SETTLE_STABLE_CHECKS", unusable);
        testing::set("COLDARR_SETTLE_MAX_WAIT", unusable);
        assert_eq!(timing(&engine.move_options()), default, "{unusable}");
    }

    // The storage check travels with them.
    let cold = setup
        .tier("cold", TierDomain::Library, TierRole::Cold)
        .paths[0]
        .clone();
    let check = setup.engine().move_options().check_storage.unwrap();
    check().unwrap();
    fs::remove_dir(cold).unwrap();
    assert!(check().is_err());
}
