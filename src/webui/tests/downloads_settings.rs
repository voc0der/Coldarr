use super::fakes::unfinished;
use super::*;
use crate::config::{RemovalMode, TorrentsConfig, TrackerOverride};
use crate::logging::capture;
use crate::testserver::{Reply, Server as Fake};
use crate::time::Time;
use crate::webui::scheduler::Task;

/// A fresh install with qBittorrent connected.
fn connected() -> (Site, Qbit) {
    let (setup, qbit) = (Setup::new(), Qbit::new());
    setup.connect("qbittorrent", &qbit.server.url);
    (setup.sign_in(), qbit)
}

impl Site {
    fn torrents(&self) -> TorrentsConfig {
        self.server.config().torrents.clone()
    }

    fn save_downloads(&self, form: &str, fields: &[(&str, &str)]) -> String {
        self.submit(&format!("/settings/downloads/{form}"), fields)
    }

    fn downloads_settings(&self) -> String {
        self.page("/settings/downloads")
    }
}

fn rule(label: &str, action: LabelAction, app: &str) -> LabelRule {
    LabelRule {
        label: label.into(),
        action,
        imported_by: app.into(),
    }
}

/// The part of the page about one label.
fn row<'a>(page: &'a str, label: &str) -> &'a str {
    let start = format!(r#"<td class="mono">{label}<input"#);
    let (_, row) = page
        .split_once(&start)
        .unwrap_or_else(|| panic!("no {label} in:\n{page}"));
    row.split("</tr>").next().unwrap()
}

/// The table lists qBittorrent's labels as they are now, and any saved rule whose label it
/// no longer has - until someone removes it, as a category can go and come back.
#[test]
fn a_rule_outlives_its_label() {
    let (site, qbit) = connected();
    for name in ["movies", "tv"] {
        qbit.state().categories.insert(name.into(), String::new());
    }
    qbit.state().tags = vec!["transfer".into(), "tv".into()];
    let page = site.downloads_settings();
    assert_has(
        row(&page, "movies"),
        &["<td>category</td>", r#"name="label_0" value="movies""#],
    );
    assert_has(
        row(&page, "transfer"),
        &["<td>tag</td>", r#"name="action_1""#],
    );
    assert_has(row(&page, "tv"), &["<td>category and tag</td>"]);

    let page = site.save_downloads(
        "labels",
        &[
            ("label_0", "movies"),
            ("action_0", "move"),
            ("imported_by_0", "radarr"),
            ("label_1", "transfer"),
            ("action_1", "ignore"),
            // Nothing imports what's never touched.
            ("imported_by_1", "sonarr"),
            // No rule, so nothing to keep.
            ("label_2", "tv"),
            ("action_2", ""),
            ("imported_by_2", "sonarr"),
        ],
    );
    assert_has(&page, &["Label rules saved."]);
    let transfer = rule("transfer", LabelAction::Ignore, "");
    let want = [
        rule("movies", LabelAction::Move, "radarr"),
        transfer.clone(),
    ];
    assert_eq!(site.torrents().labels, want);

    qbit.state().categories.remove("movies");
    let page = site.downloads_settings();
    let gone = [
        "not in qBittorrent now",
        "Remove this rule",
        r#"value="move" selected"#,
    ];
    assert_has(row(&page, "movies"), &gone);
    assert_eq!(page.matches("Remove this rule").count(), 1);
    // It's last, after everything qBittorrent has.
    assert_has(row(&page, "movies"), &[r#"name="action_2""#]);
    let page = site.save_downloads(
        "labels",
        &[
            ("label_0", "transfer"),
            ("action_0", "ignore"),
            ("label_1", "tv"),
            ("action_1", ""),
            ("label_2", "movies"),
            ("action_2", "move"),
            ("remove_2", "on"),
        ],
    );
    assert_lacks(&page, &["movies"]);
    assert_eq!(site.torrents().labels, [transfer]);
}

/// Without qBittorrent's labels the saved rules still show, along with why.
#[test]
fn saved_rules_show_without_qbittorrent() {
    let (site, qbit) = connected();
    site.configure(|config| {
        config.torrents.labels = vec![rule("movies", LabelAction::Move, "radarr")];
    });
    drop(qbit);
    let page = site.downloads_settings();
    assert_has(
        &page,
        &[
            "Couldn&#39;t read qBittorrent&#39;s labels",
            "current trackers: ",
        ],
    );
    row(&page, "movies");

    site.server.connections.delete("qbittorrent").unwrap();
    let page = site.downloads_settings();
    assert_has(&page, &["qBittorrent isn&#39;t connected"]);
    row(&page, "movies");

    site.break_history();
    let page = site.downloads_settings();
    assert_has(&page, &["parsing history"]);
    row(&page, "movies");
    // And a scan says the same, without counting as one.
    let page = site.save_downloads("trackers/scan", &[]);
    assert_has(&page, &["alert-error", "parsing history"]);
    assert!(site.server.timing(Task::ScanTrackers).last_ran.is_zero());
}

#[test]
fn how_downloads_move_can_be_set() {
    let (site, qbit) = connected();
    qbit.state().categories.insert("seed".into(), String::new());
    let page = site.downloads_settings();
    assert_has(
        &page,
        &[
            r#"name="settle_days" min="1" step="1" value="3""#,
            r#"<option value="seed">"#,
        ],
    );
    assert_has(row(&page, "seed"), &["Managed - it's the seed label"]);

    let save = |days: &str, label: &str| {
        let form = [
            ("settle_days", days),
            ("seed_label", label),
            ("allow_disabling_auto_tmm", "on"),
        ];
        site.save_downloads("moving", &form)
    };
    for (days, label) in [("0", "seed"), ("two", "seed"), ("3", "  ")] {
        assert_has(&save(days, label), &["alert-error"]);
    }
    assert_eq!(site.torrents().settle_days, 3);
    let page = save("7", " archive ");
    assert_has(
        &page,
        &[
            "Moving settings saved.",
            r#"name="allow_disabling_auto_tmm" checked"#,
        ],
    );
    let saved = site.torrents();
    assert_eq!((saved.settle_days, &*saved.seed_label), (7, "archive"));
    assert!(saved.allow_disabling_auto_tmm);

    // A label that's never touched can't be the one given to what has moved.
    site.configure(|config| {
        config.torrents.labels = vec![rule("keep", LabelAction::Ignore, "")];
    });
    assert_has(&save("7", "keep"), &["alert-error", "seed label"]);
    assert_eq!(site.torrents().seed_label, "archive");
}

#[test]
fn seeding_rules_keep_only_a_trackers_host() {
    let (site, qbit) = connected();
    let mut torrent = unfinished("a1", "A", "", "/downloads", 100);
    torrent["tracker"] = "https://live.example.com/announce/KEY".into();
    qbit.state().torrents.push(torrent);
    qbit.state()
        .trackers
        .insert("a1".into(), vec!["tracker.example.org".into()]);
    let page = site.downloads_settings();
    assert_has(
        &page,
        &[r#"name="min_seed_days" min="0" step="1" value="0""#],
    );
    assert_has(&page, &[r#"name="grace_days" min="0" step="1" value="7""#]);
    // The trackers in use now are offered before there's been a scan.
    assert_has(
        &page,
        &[
            "Trackers not scanned yet",
            r#"<option value="live.example.com">"#,
        ],
    );
    assert_lacks(&page, &["KEY"]);

    let defaults = |days: &str, grace: &str| {
        site.save_downloads("seeding", &[("min_seed_days", days), ("grace_days", grace)])
    };
    assert_has(&defaults("-1", "3"), &["0 or more"]);
    assert_has(&defaults("14", ""), &["0 or more"]);
    assert_has(&defaults("14", "0"), &["Seeding defaults saved."]);
    let seeding = site.torrents().seeding;
    assert_eq!((seeding.min_seed_days, seeding.grace_days), (14, Some(0)));

    let save = |host: &str, days: &str| {
        site.save_downloads("trackers", &[("host", host), ("min_seed_days", days)])
    };
    let page = save("https://Tracker.Example.org:443/announce/SECRETKEY", "21");
    assert_has(&page, &["Override for tracker.example.org saved."]);
    save("tracker.example.org", "30");
    save("gone.example.net", "0");
    for (host, days) in [("", "5"), ("tracker.example.org", "soon")] {
        assert_has(&save(host, days), &["needs a tracker host"]);
    }
    let rule = |host: &str, min_seed_days| TrackerOverride {
        host: host.into(),
        min_seed_days,
    };
    let want = [rule("tracker.example.org", 30), rule("gone.example.net", 0)];
    assert_eq!(site.torrents().seeding.overrides, want);
    let saved = std::fs::read_to_string(site.at("coldarr.yaml")).unwrap();
    assert_lacks(&saved, &["SECRETKEY", "announce"]);

    // Once scanned, it shows which overrides are in use.
    let page = site.save_downloads("trackers/scan", &[]);
    assert_has(
        &page,
        &["1 download(s) looked up", "Trackers last scanned: "],
    );
    assert_has(
        &page,
        &[
            r#"<option value="tracker.example.org">"#,
            "30 days",
            "forever</td>",
        ],
    );
    assert_eq!(page.matches("none right now").count(), 1);
    let page = site.save_downloads("trackers/delete", &[("host", "gone.example.net")]);
    assert_has(&page, &["Override for gone.example.net removed."]);
    assert_eq!(site.torrents().seeding.overrides, want[..1]);

    let _scanning = site.server.busy.trackers.lock().unwrap();
    let page = site.save_downloads("trackers/scan", &[]);
    assert_has(&page, &["a tracker scan is already in progress"]);
}

#[test]
fn trackers_are_looked_up_once() {
    let (site, qbit) = connected();
    let add = |hash: &str| {
        qbit.state()
            .torrents
            .push(unfinished(hash, hash, "", "/downloads", 100));
        qbit.state()
            .trackers
            .insert(hash.into(), vec!["tracker.example.org".into()]);
    };
    add("a1");
    let now = Time::now();
    site.server.run_scheduled(Task::ScanTrackers, now);
    assert_eq!(site.server.timing(Task::ScanTrackers).last_ran, now);
    add("b1");
    let page = site.submit("/settings/scheduler/scan_trackers/run", &[]);
    assert_has(&page, &["Tracker scan finished - 1 download(s) looked up."]);
    assert!(site.server.timing(Task::ScanTrackers).last_ran > now);
    drop(qbit);
    let page = site.submit("/settings/scheduler/scan_trackers/run", &[]);
    assert_has(&page, &["listing qBittorrent"]);
    assert_lacks(&page, &["alert-ok"]);
}

#[test]
fn removal_has_to_be_chosen() {
    let (site, _qbit) = connected();
    let page = site.downloads_settings();
    assert_has(
        &page,
        &[
            r#"value="off" checked"#,
            r#"name="max_per_run" min="1" step="1" value="25""#,
        ],
    );
    let save = |mode: &str, most: &str| {
        site.save_downloads("removal", &[("mode", mode), ("max_per_run", most)])
    };
    assert_has(
        &save("report", "10"),
        &["Removal settings saved.", r#"value="report" checked"#],
    );
    for (mode, most) in [("remove", "0"), ("purge", "5")] {
        assert_has(&save(mode, most), &["alert-error"]);
    }
    // One that can't be written down isn't acted on either.
    std::fs::create_dir(site.at("coldarr.yaml.tmp")).unwrap();
    let page = save("remove", "10");
    assert_has(&page, &["alert-error"]);
    assert_lacks(&page, &["Removal settings saved."]);
    let removal = site.torrents().removal;
    assert_eq!(
        (removal.mode, removal.max_per_run),
        (RemovalMode::Report, 10)
    );
    assert!(!capture::contains("SECRETKEY"));
}

#[test]
fn labels_that_cant_all_be_read_are_not_shown_in_part() {
    let setup = Setup::new();
    let qbit = Fake::new(|request| match request.path.as_str() {
        "/api/v2/torrents/tags" => Reply::status(500, "boom"),
        _ => Reply::ok(r#"{"movies": {"name": "movies"}}"#),
    });
    setup.connect("qbittorrent", &qbit.url);
    let page = setup.sign_in().downloads_settings();
    assert_has(
        &page,
        &["read qBittorrent&#39;s labels", "/api/v2/torrents/tags"],
    );
    assert_lacks(&page, &[r#"value="movies""#]);
}
