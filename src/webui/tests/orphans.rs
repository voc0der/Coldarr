use super::fakes::finished;
use super::*;
use crate::orphans::{Candidate, Snapshot};
use crate::time::Time;
use crate::webui::scheduler::Task;

const DELETE: &str = r#"action="/settings/orphans/delete""#;

#[test]
fn the_page_shows_the_last_scan() {
    let page = Setup::new().sign_in().page("/settings/orphans");
    assert_has(
        &page,
        &["Never scanned yet.", "Candidates", "Not scanned yet"],
    );
    assert_lacks(&page, &["Download folders"]);

    let leftover = |path: &str, gib: u64| Candidate {
        path: path.into(),
        tier_name: "cold".into(),
        tier_role: TierRole::Cold,
        size_bytes: gib << 30,
        ..Candidate::default()
    };
    let scanned_at = Time::parse("2026-09-30T04:05:00Z").unwrap();
    let found = Snapshot {
        candidates: vec![leftover("/cold/Small", 1), leftover("/cold/Big", 5)],
        scanned_at,
        tier_writable: [("/hot".into(), true), ("/cold".into(), false)].into(),
        tier_write_error: [("/cold".into(), "read-only file system".into())].into(),
        warnings: vec!["skipping /sat: is the drive mounted?".into()],
    };
    let setup = Setup::new();
    let file = setup.at("coldarr-orphans.json");
    std::fs::write(file, serde_json::to_string(&found).unwrap()).unwrap();
    let page = setup.sign_in().page("/settings/orphans");
    let scanned = scanned_at.format_local("%Y-%m-%d %H:%M");
    assert_has(
        &page,
        &[
            &format!("Last scanned: {scanned}"),
            "2 folder(s), 6.0 GB total",
            "read-only - read-only file system",
            "is the drive mounted?",
        ],
    );
    assert_eq!(page.matches("</svg> writable").count(), 1);
    assert!(page.find("/cold/Big") < page.find("/cold/Small"));
}

#[test]
fn a_scan_lists_what_no_app_knows() {
    let (setup, radarr) = Setup::library();
    let leftover = setup.at("cold/Leftover");
    std::fs::create_dir(&leftover).unwrap();
    let site = setup.sign_in();
    let page = site.submit("/settings/orphans/scan", &[]);
    assert_has(&page, &["Scan finished.", &leftover]);
    let ran = site.server.timing(Task::ScanOrphans).last_ran;
    assert!(!ran.is_zero());

    // One at a time, and one that fails says why.
    let scanning = site.server.busy.orphans.lock().unwrap();
    let page = site.submit("/settings/orphans/scan", &[]);
    assert_has(&page, &["a scan is already in progress"]);
    drop(scanning);
    radarr.fail("/api/v3/movie");
    let page = site.submit("/settings/orphans/scan", &[]);
    assert_has(&page, &["fetching radarr movies", &leftover]);
    assert_eq!(site.server.timing(Task::ScanOrphans).last_ran, ran);
}

/// Download folders are compared against qBittorrent, loose files included. What it doesn't
/// know can be deleted, where the tier isn't read-only.
#[test]
fn download_leftovers_can_be_deleted() {
    let (setup, qbit, _radarr) = Setup::downloads();
    let (leftover, stray) = (setup.at("ssd/Leftover"), setup.at("seed/stray.mkv"));
    std::fs::create_dir(&leftover).unwrap();
    std::fs::write(&stray, [0; 64]).unwrap();
    qbit.add(finished("a1", "Seeding", "manual", &setup.at("ssd")));
    let site = setup.sign_in();
    let delete = |path: &str| site.submit("/settings/orphans/delete", &[("path", path)]);

    let page = site.submit("/settings/orphans/scan", &[]);
    assert_has(
        &page,
        &["Download folders", "Library folders", &leftover, &stray],
    );
    assert_has(
        &page,
        &[
            "2 item(s)",
            "Read-only, so no Delete button",
            "<strong>ssd</strong>, <strong>seed</strong>",
        ],
    );
    assert_lacks(&page, &["ssd/Seeding", DELETE]);
    // Making up the request doesn't help.
    assert_has(&delete(&leftover), &["is read-only"]);

    site.configure(|config| config.tiers[0].allow_deletes = true);
    let page = site.page("/settings/orphans");
    assert_eq!(page.matches(DELETE).count(), 1);
    assert_has(&page, &["A delete is permanent"]);

    // Not while a scan could be listing it, nor without knowing what Coldarr moved there.
    let scanning = site.server.busy.orphans.lock().unwrap();
    assert_has(&delete(&leftover), &["a scan is in progress"]);
    drop(scanning);
    let history = site.at("history.json");
    std::fs::write(&history, "{").unwrap();
    assert_has(&delete(&leftover), &["parsing history"]);
    std::fs::remove_file(&history).unwrap();
    assert!(std::fs::exists(&leftover).unwrap());

    assert_has(&delete(&leftover), &[&format!("Deleted {leftover}")]);
    assert!(!std::fs::exists(&leftover).unwrap());
    assert!(std::fs::exists(&stray).unwrap());
}

#[test]
fn a_scheduled_scan_says_what_it_found() {
    let (mut setup, _qbit, _radarr) = Setup::downloads();
    setup.config.notifications.verbose = true;
    let apprise = setup.apprise();
    std::fs::create_dir(setup.at("ssd/Leftover")).unwrap();
    let site = setup.sign_in();
    site.server.run_scheduled(Task::ScanOrphans, Time::now());
    let notes = apprise.notes();
    assert_eq!(notes.len(), 2);
    let title = "Orphaned storage scan finished";
    notes[0].check(
        "warning",
        title,
        &["0 folder(s)", "1 item(s) in download folders"],
    );
    notes[1].check("warning", "Orphaned download Leftover", &["ssd"]);
}

#[test]
fn a_scan_that_finds_nothing_amiss_says_so() {
    let (library, _radarr) = Setup::library();
    let (downloads, _qbit, _radarr) = Setup::downloads();
    for (setup, body) in [
        (library, "0 folder(s) found"),
        (downloads, "0 item(s) in download folders found"),
    ] {
        let apprise = setup.apprise();
        let site = setup.sign_in();
        site.server.run_scheduled(Task::ScanOrphans, Time::now());
        let notes = apprise.notes();
        assert_eq!(notes.len(), 1);
        notes[0].check("success", "Orphaned storage scan finished", &[body]);
    }
}
