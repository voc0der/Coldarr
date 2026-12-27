use serde_json::json;

use super::fakes::{finished, unfinished};
use super::*;

fn count(page: &str, label: &str) -> usize {
    let (before, _) = page
        .split_once(&format!("</div><div class=\"label\">{label}"))
        .unwrap();
    before.rsplit('>').next().unwrap().parse().unwrap()
}

#[test]
fn each_tier_path_and_item_is_accounted_for() {
    let (mut setup, radarr) = Setup::library();
    setup.tier("sat", TierDomain::Library, TierRole::Cold).paths = vec!["/unplugged".into()];
    setup.config.tiers[0].max_used_percent = 99.0;
    setup.tier("more", TierDomain::Library, TierRole::Hot);
    setup.config.policy.never_move_tags = vec!["keep".into()];
    let hot = setup.at("hot");
    radarr.state().tags = json!([{ "id": 7, "label": "keep" }]);
    for id in 2..=5 {
        let mut item = movie(id, &format!("Movie {id}"), &hot);
        if id == 2 {
            item["hasFile"] = json!(false);
        } else {
            item["tags"] = json!([7]);
        }
        radarr.state().movies.push(item);
    }

    let page = setup.sign_in().page("/");
    for (label, want) in [
        ("library items", 5),
        ("protected", 3),
        ("hot", 1),
        ("cold candidates", 1),
    ] {
        assert_eq!(count(&page, label), want, "{label}");
    }
    assert_has(
        &page,
        &[
            "Quality-cutoff status has never been scanned",
            "path /unplugged does not exist - is the drive mounted?",
            "reclaim max 99.0% (configured)",
            "reclaim max 97.0% (default)",
            "95.0% / 100.0%",
        ],
    );
    // Those on the test's disk share it; the unplugged one has no disk to share.
    assert_eq!(page.matches("tier-link tier-link-1").count(), 3);
    assert_eq!(page.matches("</svg> connected").count(), 1);
    assert_eq!(page.matches("not configured").count(), 2);
    assert_lacks(&page, &["Lidarr", "qBittorrent", "on seed storage"]);
}

#[test]
fn what_couldnt_be_read_is_said() {
    let (setup, radarr) = Setup::library();
    let site = setup.sign_in();
    radarr.fail("/api/v3/movie");
    assert_has(
        &site.page("/"),
        &["fetching movies from radarr", "No storage tiers"],
    );

    std::fs::write(site.at("history.json"), "{").unwrap();
    assert_has(&site.page("/"), &["parsing history"]);
}

#[test]
fn an_empty_install_says_where_to_start() {
    let page = Setup::new().sign_in().page("/");
    assert_has(&page, &["No storage tiers configured yet"]);
    assert_eq!(page.matches("not configured").count(), 3);
}

#[test]
fn downloads_are_summed_up() {
    let (setup, qbit, _radarr) = Setup::downloads();
    let (ssd, seed) = (setup.at("ssd"), setup.at("seed"));
    qbit.add(finished("a1", "Ready.ISO", "manual", &ssd));
    let mut fresh = finished("a2", "Fresh.ISO", "manual", &ssd);
    fresh["completion_on"] = json!(crate::time::Time::now().timestamp().as_second());
    qbit.add(fresh);
    qbit.add(finished("a3", "Parked", "seed", &seed));
    qbit.add(finished("a4", "Unimported", "movies", &ssd));
    qbit.add(unfinished("a5", "Partial", "manual", &ssd, 100));
    let site = setup.sign_in();

    let page = site.page("/");
    for label in [
        "downloading or busy",
        "settling",
        "ready to move",
        "held back",
    ] {
        assert_eq!(count(&page, label), 1, "{label}");
    }
    assert_eq!(count(&page, "on seed storage"), 1);
    assert_has(&page, &["qBittorrent", "downloads land here"]);
    // A downloads-only install has no library to count. And seed storage that holds
    // nothing but Coldarr's downloads isn't stuck.
    assert_lacks(
        &page,
        &["library items", "full of content Coldarr can't move"],
    );

    // Seed storage capped below what's already there, none of it Coldarr's to move.
    site.server
        .update_config(|config| {
            config.tiers[1].max_used_percent = 0.0001;
            config.tiers[1].target_used_percent = 0.0001;
            Ok(())
        })
        .unwrap();
    assert_has(
        &site.page("/"),
        &["full of content Coldarr can't move", "text-danger"],
    );

    // Without qBittorrent, the rest of the dashboard still shows.
    drop(qbit);
    assert_has(
        &site.page("/"),
        &["Couldn&#39;t read downloads", "Storage tiers", "ssd"],
    );
}
