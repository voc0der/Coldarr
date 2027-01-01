use std::fs;

use super::*;
use crate::config::NotificationService;
use crate::notify::DEFAULT_BODY;
use crate::testserver::{self, Reply};

/// Makes the next write to a file fail.
fn block(site: &Site, file: &str) {
    fs::create_dir(site.at(&format!("{file}.tmp"))).unwrap();
}

fn stored(site: &Site, app: &str) -> Connection {
    site.server.connections.get(app).unwrap_or_default()
}

#[test]
fn the_nav_shows_what_applies() {
    let library = ["href=\"/plan\"", "href=\"/history\""];
    let downloads = ["href=\"/downloads\"", "href=\"/settings/downloads\""];

    let site = Setup::new().sign_in();
    let page = site.page("/settings/connections");
    assert_has(&page, &library);
    assert_lacks(&page, &downloads);
    // Icons are drawn, not spelled out.
    assert_has(&page, &["<svg"]);
    assert_lacks(&page, &["&#60;svg", "&lt;svg"]);

    site.server
        .connections
        .set("qbittorrent", connection("http://qbittorrent:8080"))
        .unwrap();
    let page = site.page("/settings/connections");
    assert_has(&page, &downloads);
    assert_lacks(&page, &library);

    let mut setup = Setup::new();
    setup.tier("hot", TierDomain::Library, TierRole::Hot);
    setup.connect("qbittorrent", "http://qbittorrent:8080");
    let page = setup.sign_in().page("/settings/connections");
    assert_has(&page, &downloads);
    assert_has(&page, &library);
}

#[test]
fn connections_are_saved_without_showing_their_key() {
    let site = Setup::new().sign_in();
    let save = |app: &str, form: &[(&str, &str)]| {
        site.submit(&format!("/settings/connections/{app}"), form)
    };
    assert_has(&save("radarr", &[("api_key", "k")]), &["URL is required"]);
    assert_has(
        &save("radarr", &[("url", "http://radarr:7878")]),
        &["API key is required"],
    );
    assert!(site.server.connections.get("radarr").is_none());

    let form = [("url", " http://radarr:7878 "), ("api_key", " key-1 ")];
    let page = save("radarr", &form);
    assert_has(
        &page,
        &[
            "radarr connection saved.",
            "(unchanged - leave blank to keep it for this URL)",
            "confirm('Remove the stored radarr connection?')",
        ],
    );
    assert_lacks(&page, &["key-1"]);
    let want = Connection {
        api_key: "key-1".into(),
        ..connection("http://radarr:7878")
    };
    assert_eq!(stored(&site, "radarr"), want);

    // A blank key keeps the saved one, for the same URL however it's written.
    save("radarr", &[("url", "HTTP://Radarr:7878/")]);
    assert_eq!(
        stored(&site, "radarr"),
        Connection {
            url: "HTTP://Radarr:7878/".into(),
            ..want
        }
    );
    let page = save("radarr", &[("url", "http://radarr.lan:7878")]);
    assert_has(
        &page,
        &["Enter the API key again for this URL: a saved API key"],
    );
    assert_eq!(stored(&site, "radarr").url, "HTTP://Radarr:7878/");

    // Jellyfin alone can be saved switched off.
    save(
        "jellyfin",
        &[("url", "http://jellyfin:8096"), ("api_key", "jf")],
    );
    assert!(!stored(&site, "jellyfin").enabled);
    let page = save(
        "jellyfin",
        &[("url", "http://jellyfin:8096"), ("enabled", "on")],
    );
    assert!(stored(&site, "jellyfin").enabled && stored(&site, "jellyfin").api_key == "jf");
    assert_has(&page, &[r#"name="enabled" checked"#]);
}

#[test]
fn a_qbittorrent_login_is_optional() {
    let site = Setup::new().sign_in();
    const URL: (&str, &str) = ("url", "http://qbittorrent:8080");
    let save = |form: &[(&str, &str)]| site.submit("/settings/connections/qbittorrent", form);
    let login = || {
        let conn = stored(&site, "qbittorrent");
        (conn.username, conn.password, conn.api_key)
    };
    let strings = |u: &str, p: &str, k: &str| (u.to_string(), p.to_string(), k.to_string());

    assert_has(&save(&[URL]), &["qbittorrent connection saved."]);
    save(&[URL, ("username", " admin "), ("password", "pa ss")]);
    assert_eq!(login(), strings("admin", "pa ss", ""));
    let page = save(&[URL, ("username", "admin"), ("api_key", "k")]);
    assert_eq!(login(), strings("admin", "pa ss", "k"));
    assert_has(&page, &[r#"value="admin""#, "Forget the saved API key"]);
    assert_lacks(&page, &["pa ss"]);

    let elsewhere = ("url", "http://elsewhere:8080");
    let forget = ("clear_api_key", "on");
    assert_has(
        &save(&[elsewhere, ("username", "admin")]),
        &["Enter the API key again for this URL, or tick Forget the saved API key"],
    );
    assert_has(
        &save(&[elsewhere, ("username", "admin"), forget]),
        &["Enter the password again for this URL"],
    );
    assert_eq!(login(), strings("admin", "pa ss", "k"));
    save(&[elsewhere, ("username", ""), forget]);
    assert_eq!(login(), strings("", "", ""));
}

#[test]
fn testing_a_connection_never_sends_saved_secrets_elsewhere() {
    let app = testserver::Server::new(|r| match (r.path.as_str(), r.header("x-api-key")) {
        ("/api/v2/auth/login", _) => Reply::ok("Ok.").with_header("Set-Cookie", "SID=s; Path=/"),
        ("/api/v2/app/version", _) if r.header("cookie").is_empty() => Reply::status(403, ""),
        ("/api/v2/app/version", _) => Reply::ok("v5.0.4"),
        (_, "wrong") => Reply::status(401, "Unauthorized"),
        _ => Reply::ok(r#"{"version": "5.2.0"}"#),
    });
    let url = ("url", app.url.as_str());
    let site = Setup::new().sign_in();
    let test = |name: &str, form: &[(&str, &str)]| {
        site.submit(&format!("/settings/connections/{name}/test"), form)
    };
    assert_has(
        &test("radarr", &[]),
        &["Failed: URL and API key are required to test"],
    );
    assert_has(
        &test("qbittorrent", &[]),
        &["Failed: URL is required to test"],
    );

    // What's typed is tested before it's saved.
    assert_has(
        &test("radarr", &[url, ("api_key", "typed")]),
        &["Connected - version 5.2.0"],
    );
    assert_has(
        &test("radarr", &[url, ("api_key", "wrong")]),
        &["Failed:", "401"],
    );
    let saved = Connection {
        api_key: "saved".into(),
        ..connection(&app.url)
    };
    site.server.connections.set("radarr", saved).unwrap();
    for form in [vec![], vec![url], vec![("url", &*format!("{}/", app.url))]] {
        assert_has(&test("radarr", &form), &["Connected"]);
    }
    let keys: Vec<String> = app
        .requests()
        .iter()
        .map(|r| r.header("x-api-key").to_string())
        .collect();
    assert_eq!(keys, ["typed", "wrong", "saved", "saved", "saved"]);

    // The login is borrowed too, unless the form says to sign in without one.
    let login = Connection {
        url: app.url.clone(),
        username: "admin".into(),
        password: "secret".into(),
        ..Connection::default()
    };
    site.server.connections.set("qbittorrent", login).unwrap();
    assert_has(&test("qbittorrent", &[]), &["Connected - version v5.0.4"]);
    assert_has(
        &test("qbittorrent", &[url, ("username", "admin")]),
        &["Connected"],
    );
    let logins = app.requests_to("/api/v2/auth/login");
    assert!(logins.len() == 2 && logins.iter().all(|r| r.form("password") == "secret"));
    assert_has(
        &test("qbittorrent", &[url, ("username", "")]),
        &["needs a login"],
    );

    let elsewhere = testserver::Server::fixed(401, "");
    let there = ("url", elsewhere.url.as_str());
    assert_has(&test("radarr", &[there]), &["Enter the API key again"]);
    let form = [there, ("username", "admin")];
    assert_has(&test("qbittorrent", &form), &["Enter the password again"]);
    assert!(elsewhere.requests().is_empty());
}

#[test]
fn external_urls_are_saved_on_their_own() {
    let site = Setup::new().sign_in();
    let form = [("external_url", " https://radarr.example.com ")];
    let page = site.submit("/settings/connections/radarr/external-url", &form);
    assert_has(
        &page,
        &[
            "radarr external URL saved.",
            r#"value="https://radarr.example.com""#,
        ],
    );
    let form = [("url", "http://radarr:7878"), ("api_key", "k")];
    site.submit("/settings/connections/radarr", &form);
    assert_eq!(
        stored(&site, "radarr").external_url,
        "https://radarr.example.com"
    );
    assert_eq!(page.matches(r#"name="external_url""#).count(), 3);
    assert_eq!(page.matches(r#"name="username""#).count(), 1);

    let page = site.submit("/settings/connections/radarr/delete", &[]);
    assert_has(&page, &["radarr connection removed."]);
    assert!(site.server.connections.get("radarr").is_none());
}

#[test]
fn connections_from_the_environment_are_read_only() {
    env::testing::set("QBITTORRENT_URL", "http://qbittorrent:8080");
    let site = Setup::new().sign_in();
    let page = site.page("/settings/connections");
    assert_has(
        &page,
        &[
            "<code>QBITTORRENT_URL</code> / <code>QBITTORRENT_API_KEY</code> / <code>QBITTORRENT_USERNAME</code>",
            r#"<span class="mono">http://qbittorrent:8080</span>"#,
        ],
    );
    assert_lacks(&page, &[r#"action="/settings/connections/qbittorrent""#]);
}

#[test]
fn connection_changes_that_fail_say_so() {
    let site = Setup::new().sign_in();
    for action in ["", "/test", "/external-url", "/delete"] {
        let response = site.post(&format!("/settings/connections/emby{action}"), &[]);
        assert_eq!(response.status, StatusCode::NOT_FOUND);
        assert_eq!(text(&response), "unknown app\n");
    }
    site.server
        .connections
        .set("radarr", connection("http://radarr:7878"))
        .unwrap();
    block(&site, "connections.enc.json");
    let form = [("url", "http://radarr:7878")];
    for action in ["", "/external-url", "/delete"] {
        let page = site.submit(&format!("/settings/connections/radarr{action}"), &form);
        assert_has(&page, &["alert-error"]);
        assert_lacks(&page, &["alert-ok"]);
    }
}

const COLD: [(&str, &str); 7] = [
    ("role", "cold"),
    ("media_movie", "on"),
    ("media_tv", "on"),
    ("require_mount", "on"),
    ("target_used_percent", "90"),
    ("max_used_percent", "95"),
    ("access", "allow_deletes"),
];

/// The tier form filled in for a cold tier, with `over` in place of the usual answers.
fn cold<'a>(over: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let kept = COLD
        .into_iter()
        .filter(|(name, _)| !over.iter().any(|(n, _)| n == name));
    kept.chain(over.iter().copied()).collect()
}

#[test]
fn tiers_are_added_as_the_form_says() {
    let site = Setup::new().sign_in();
    assert_has(
        &site.page("/settings/tiers"),
        &["No storage tiers configured yet"],
    );
    assert_has(
        &site.page("/settings/tiers/new"),
        &["<h1>Add storage tier</h1>", r#"action="/settings/tiers""#],
    );
    for (over, want) in [
        ([("name", " "), ("paths", "/sat")], "name is required"),
        (
            [("paths", "/sat"), ("target_used_percent", "ninety")],
            "name is required",
        ),
        (
            [("name", "sat"), ("target_used_percent", "ninety")],
            "target used percent must be a number",
        ),
        (
            [("name", "sat"), ("max_used_percent", "95%")],
            "max used percent must be a number",
        ),
        ([("name", "sat"), ("paths", "mnt/sat")], "must be absolute"),
        ([("name", "sat"), ("role", "warm")], "role must be"),
    ] {
        let page = site.submit("/settings/tiers", &cold(&over));
        assert_has(
            &page,
            &[
                want,
                "<h1>Add storage tier</h1>",
                r#"name="media_tv" checked"#,
            ],
        );
    }
    assert!(site.server.config().tiers.is_empty());

    let form = cold(&[
        ("name", " sat&1 "),
        ("paths", "/sat\r\n\r\n  /sat/more \r\n"),
    ]);
    let response = site.post("/settings/tiers", &form);
    assert_eq!(
        (response.status, location(&response)),
        (StatusCode::SEE_OTHER, "/settings/tiers")
    );
    let want = Tier {
        name: "sat&1".into(),
        role: TierRole::Cold,
        paths: vec!["/sat".into(), "/sat/more".into()],
        media: vec![MediaType::Movie, MediaType::Tv],
        require_mount: true,
        target_used_percent: 90.0,
        max_used_percent: 95.0,
        ..Tier::default()
    };
    assert_eq!(site.server.config().tiers, std::slice::from_ref(&want));
    assert_eq!(
        Config::load_for_server(&site.at("coldarr.yaml"))
            .unwrap()
            .tiers,
        [want]
    );
    let page = site.submit("/settings/tiers", &form);
    assert_has(
        &page,
        &["a storage tier named &#34;sat&#38;1&#34; already exists"],
    );

    let page = site.page("/settings/tiers");
    assert_has(
        &page,
        &[
            "sat&#38;1",
            r#"href="/settings/tiers/sat%261/edit""#,
            r"confirm('Delete storage tier sat\u00261?",
            "target 90.0% / max 95.0%",
            "requires its own mounted drive",
            "does not exist",
        ],
    );
    let page = site.page("/settings/tiers/sat%261/edit");
    assert_has(
        &page,
        &[
            "<h1>Edit storage tier</h1>",
            r#"action="/settings/tiers/sat%261""#,
            "/sat\n/sat/more</textarea>",
            r#"value="90""#,
            r#"value="cold" selected"#,
        ],
    );
}

#[test]
fn tiers_are_edited_and_deleted() {
    let mut setup = Setup::new();
    let hot = setup.tier("hot", TierDomain::Library, TierRole::Hot).paths[0].clone();
    let path = setup
        .tier("cold", TierDomain::Library, TierRole::Cold)
        .paths[0]
        .clone();
    let site = setup.sign_in();
    let names = || {
        let config = site.server.config();
        config
            .tiers
            .iter()
            .map(|tier| tier.name.clone())
            .collect::<Vec<_>>()
    };
    let form = |name: &'static str| cold(&[("name", name), ("paths", &path)]);

    let page = site.page("/settings/tiers");
    assert_has(
        &page,
        &[
            "reclaim max 97.0% (default)",
            "no mount check",
            "shares a disk",
            &format!("{path} (cold)"),
        ],
    );
    // Zero and blank both leave a hot tier with the default, and anything else overrides it.
    for (max, want, shown) in [
        ("0", 0.0, "97.0% (default)"),
        ("", 0.0, "97.0% (default)"),
        ("99", 99.0, "99.0% (configured)"),
    ] {
        let form = [
            ("name", "hot"),
            ("role", "hot"),
            ("media_tv", "on"),
            ("paths", &hot),
            ("max_used_percent", max),
            ("target_used_percent", "x"),
        ];
        assert_eq!(
            site.post("/settings/tiers/hot", &form).status,
            StatusCode::SEE_OTHER
        );
        assert_eq!(site.server.config().tiers[0].max_used_percent, want);
        assert_has(&site.page("/settings/tiers"), &[shown]);
    }

    let page = site.submit("/settings/tiers/cold", &form("hot"));
    assert_has(
        &page,
        &[
            "a storage tier named &#34;hot&#34; already exists",
            "Edit storage tier",
        ],
    );
    let page = site.submit("/settings/tiers/archive", &form("archive"));
    assert_has(&page, &["storage tier &#34;archive&#34; not found"]);
    assert_eq!(
        site.get("/settings/tiers/archive/edit").status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        site.post("/settings/tiers/cold", &form("cold")).status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        site.post("/settings/tiers/cold", &form("deep")).status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(names(), ["hot", "deep"]);

    assert_eq!(
        location(&site.post("/settings/tiers/deep/delete", &[])),
        "/settings/tiers"
    );
    assert_eq!(names(), ["hot"]);
    block(&site, "coldarr.yaml");
    assert_has(
        &site.submit("/settings/tiers/hot/delete", &[]),
        &["alert-error"],
    );
    assert_eq!(names(), ["hot"]);
}

#[test]
fn downloads_tiers_need_qbittorrent() {
    let site = Setup::new().sign_in();
    let offers = r#"name="domain""#;
    assert_lacks(&site.page("/settings/tiers/new"), &[offers]);
    site.server
        .connections
        .set("qbittorrent", connection("http://qbittorrent:8080"))
        .unwrap();
    assert_has(&site.page("/settings/tiers/new"), &[offers]);

    let add = |form: &[(&str, &str)]| {
        assert_eq!(
            site.post("/settings/tiers", form).status,
            StatusCode::SEE_OTHER
        );
        site.server.config().tiers.last().unwrap().clone()
    };
    let downloads = ("domain", "downloads");
    // The parts that don't apply are left out, and anything short of an explicit choice is
    // read-only.
    let ssd = add(&[
        ("name", "ssd"),
        downloads,
        ("role", "hot"),
        ("paths", "/ssd"),
        ("media_movie", "on"),
        ("max_used_percent", "80"),
        ("access", "bogus"),
    ]);
    assert!(ssd.is_downloads() && ssd.media.is_empty() && !ssd.allow_deletes);
    assert_eq!(ssd.max_used_percent, 0.0);
    let seed = add(&cold(&[("name", "seed"), downloads, ("paths", "/seed")]));
    assert!(seed.is_downloads() && seed.media.is_empty() && seed.allow_deletes);
    assert_eq!(seed.max_used_percent, 95.0);
    let sat = add(&cold(&[
        ("name", "sat"),
        ("domain", "library"),
        ("paths", "/sat"),
    ]));
    assert!(!sat.is_downloads() && !sat.allow_deletes);

    let page = site.page("/settings/tiers");
    assert_eq!(page.matches("> downloads</span>").count(), 2);
    assert_has(
        &page,
        &[
            "Coldarr may delete orphaned files here",
            "download drive",
            "seed storage &middot; target 90.0%",
        ],
    );

    // An existing one keeps its choice even without qBittorrent.
    site.server.connections.delete("qbittorrent").unwrap();
    let page = site.page("/settings/tiers/seed/edit");
    assert_has(
        &page,
        &[
            r#"<option value="downloads" selected>"#,
            r#"value="allow_deletes" checked"#,
        ],
    );
}

/// Submits one of the notification forms, for one service.
fn notify(site: &Site, form: &str, service: &str, fields: &[(&str, &str)]) -> String {
    let fields = [&[("service", service)], fields].concat();
    site.submit(&format!("/settings/notifications{form}"), &fields)
}

#[test]
fn notifications_are_saved_with_their_url_encrypted() {
    let site = Setup::new().sign_in();
    let save = |form: &[(&str, &str)]| notify(&site, "", "apprise", form);
    let prompt = r#"placeholder="https://notify.example.com/notify/apprise""#;
    assert_has(&site.page("/settings/notifications"), &[prompt]);
    assert_has(
        &save(&[("apprise_url", "mailto:me@example.com")]),
        &["must be a valid http:// or https:// URL"],
    );
    assert_has(&save(&[("verbose", "on")]), &["Apprise URL is required"]);
    let notifier = site.server.notifier();
    assert!(notifier.url.is_empty() && !notifier.verbose);

    let url = "https://apprise.example.com/notify/secret-key";
    let form = [
        ("apprise_url", url),
        ("verbose", "on"),
        ("markdown", "on"),
        ("tag", " mobile "),
    ];
    let page = save(&form);
    assert_has(
        &page,
        &[
            "Notification settings saved.",
            r#"name="verbose" checked"#,
            r#"value="mobile""#,
        ],
    );
    assert_lacks(&page, &["secret-key", prompt]);
    let notifier = site.server.notifier();
    assert!(notifier.verbose && notifier.markdown && notifier.tag == "mobile");
    assert!(
        !fs::read_to_string(site.at("coldarr.yaml"))
            .unwrap()
            .contains("secret-key")
    );

    // A blank URL keeps the saved one; unticked boxes switch things off.
    save(&[]);
    let notifier = site.server.notifier();
    assert!(!notifier.verbose && !notifier.markdown && notifier.url == url);

    block(&site, "connections.enc.json");
    let page = save(&[("apprise_url", "https://other.example"), ("verbose", "on")]);
    assert_has(&page, &["alert-error"]);
    assert!(!site.server.notifier().verbose);
    let remove = || notify(&site, "/delete", "apprise", &[]);
    assert_has(&remove(), &["alert-error"]);
    fs::remove_dir(site.at("connections.enc.json.tmp")).unwrap();
    assert_has(&remove(), &["Apprise URL removed."]);
    assert_eq!(site.server.notifier().url, "");

    for form in ["", "/delete", "/test"] {
        let page = notify(&site, form, "pigeon", &[("verbose", "on")]);
        assert_has(&page, &["unknown notification service"]);
    }
    assert!(!site.server.notifier().verbose);
}

/// Each service keeps its own settings, so switching between them loses nothing, and never
/// sends one's messages to another's URL.
#[test]
fn notifications_go_to_one_service_at_a_time() {
    let site = Setup::new().sign_in();
    let page = site.page("/settings/notifications");
    assert_has(&page, &[r#"<option value="apprise" selected>"#]);
    let apprise = [
        ("apprise_url", "https://apprise.example"),
        ("tag", "mobile"),
        ("markdown", "on"),
    ];
    notify(&site, "", "apprise", &apprise);

    let typed = [("apprise_url", "https://other.example"), ("tag", "other")];
    let page = notify(&site, "", "discord", &typed);
    assert_has(&page, &["Discord webhook URL is required"]);
    assert_eq!(site.server.notifier().url, "https://apprise.example");

    let url = "https://discord.com/api/webhooks/1/secret-token";
    let page = notify(&site, "", "discord", &[("discord_url", url)]);
    assert_has(
        &page,
        &[
            "Notification settings saved.",
            r#"<option value="discord" selected>"#,
            "Remove the saved Discord webhook URL?",
        ],
    );
    assert_lacks(&page, &["secret-token"]);
    let notifier = site.server.notifier();
    assert_eq!(notifier.service, NotificationService::Discord);
    assert_eq!(notifier.url, url);

    notify(&site, "", "apprise", &[("markdown", "on")]);
    let notifier = site.server.notifier();
    assert_eq!(notifier.service, NotificationService::Apprise);
    assert_eq!(notifier.url, "https://apprise.example");
    // What was typed for it while the form was for Discord never counted. This time the
    // tag was left blank.
    assert!(notifier.markdown && notifier.tag.is_empty());

    let page = notify(&site, "/delete", "discord", &[]);
    assert_has(&page, &["Discord webhook URL removed."]);
    assert_lacks(&page, &["Remove the saved Discord webhook URL?"]);
    assert_eq!(site.server.notifier().url, "https://apprise.example");
}

#[test]
fn a_custom_webhook_has_headers_and_a_body_of_its_own() {
    let site = Setup::new().sign_in();
    let save = |form: &[(&str, &str)]| notify(&site, "", "custom", form);
    let shown = "&#34;title&#34;: &#34;{{title}}&#34;";
    assert_has(&site.page("/settings/notifications"), &[shown]);

    let server = testserver::Server::fixed(200, "");
    let url = ("custom_url", &*server.url);
    let headers = ("custom_headers", "Authorization: Bearer secret-token");
    let bad = [url, ("custom_body", r#"{"text": {{title}}}"#)];
    // The body stays on the page to be corrected.
    assert_has(
        &save(&bad),
        &["must be valid JSON", "&#34;text&#34;: {{title}}"],
    );
    let bad = [url, ("custom_headers", "secret-token")];
    let page = save(&bad);
    assert_has(&page, &["Header line 1 must be written as Name: value"]);
    assert_lacks(&page, &["secret-token"]);
    assert_eq!(site.server.notifier().url, "");

    let body = ("custom_body", "{\r\n\"text\": \"{{title}}\"\r\n}");
    let page = save(&[url, headers, body, ("verbose", "on")]);
    assert_has(
        &page,
        &["saved.", "Forget the saved headers", "URL and headers?"],
    );
    assert_lacks(&page, &["secret-token", shown]);
    let yaml = fs::read_to_string(site.at("coldarr.yaml")).unwrap();
    assert!(yaml.contains("service: custom") && !yaml.contains("secret-token"));
    assert_eq!(site.server.notifier().body, "{\n\"text\": \"{{title}}\"\n}");

    // Blank headers stay as they are, but only for the URL they were saved with.
    let test = |form: &[(&str, &str)]| notify(&site, "/test", "custom", form);
    assert_has(&test(&[body]), &["Sent - check your webhook"]);
    let sent = server.requests().remove(0);
    assert_eq!(sent.header("authorization"), "Bearer secret-token");
    assert_eq!(sent.text(), r#"{"text":"Coldarr test notification"}"#);
    let other = testserver::Server::fixed(200, "");
    let moved = ("custom_url", &*other.url);
    assert_has(&test(&[moved]), &["Enter the headers again for this URL"]);
    assert_has(&save(&[moved]), &["Enter the headers again for this URL"]);
    assert!(other.requests().is_empty());

    // Saving the default body as it's shown leaves it the default.
    let body = ("custom_body", DEFAULT_BODY);
    let forget = ("clear_headers", "on");
    assert_has(&save(&[moved, forget, body]), &["saved.", shown]);
    let notifier = site.server.notifier();
    assert_eq!(notifier.url, other.url);
    assert!(notifier.headers.is_empty() && notifier.body.is_empty());
    assert_has(&test(&[]), &["Sent"]);
    assert_eq!(other.requests()[0].json()["level"], "info");
}

#[test]
fn test_notifications_use_the_form_as_typed() {
    let site = Setup::new().sign_in();
    let test = |form: &[(&str, &str)]| notify(&site, "/test", "apprise", form);
    assert_has(&test(&[]), &["Apprise URL is required"]);
    assert_has(
        &test(&[("apprise_url", "apprise.example.com")]),
        &["must be a valid http"],
    );

    let apprise = testserver::Server::fixed(200, "");
    let typed = [
        ("apprise_url", &*apprise.url),
        ("tag", "desk"),
        ("markdown", "on"),
    ];
    assert_has(&test(&typed), &["Sent - check your Apprise endpoint"]);
    let form = [("apprise_url", apprise.url.as_str()), ("tag", "saved-tag")];
    notify(&site, "", "apprise", &form);
    assert_has(&test(&[]), &["Sent"]);
    let sent: Vec<_> = apprise
        .requests()
        .iter()
        .map(testserver::Request::json)
        .collect();
    assert_eq!(
        (&sent[0]["tag"], &sent[0]["format"]),
        (&"desk".into(), &"markdown".into())
    );
    assert_eq!(
        (&sent[1]["tag"], &sent[1]["format"]),
        (&"saved-tag".into(), &().into())
    );

    let failing = testserver::Server::fixed(424, "no route for tag");
    assert_has(&test(&[("apprise_url", &failing.url)]), &["Failed:", "424"]);
}

#[test]
fn oidc_settings_are_saved_with_their_secret_encrypted() {
    let site = Setup::new().sign_in();
    let save = |form: &[(&str, &str)]| site.submit("/settings/auth", form);
    let issuer = ("issuer_url", " https://auth.example.com ");
    let client = ("client_id", "coldarr");
    let secret = ("client_secret", "s3cret");
    let post = ("client_secret_post", "on");
    let page = save(&[
        issuer,
        client,
        secret,
        post,
        ("auto_login", "on"),
        ("groups_claim", "roles"),
    ]);
    assert_has(
        &page,
        &[
            "OIDC auth settings saved.",
            "(unchanged - leave blank to keep it for this issuer)",
            r#"name="client_secret_post" checked"#,
            r#"value="roles""#,
        ],
    );
    assert_lacks(&page, &["s3cret"]);
    let oidc = site.server.config().auth.oidc.clone();
    assert_eq!(oidc.issuer_url, "https://auth.example.com");
    assert_eq!(oidc.required_group, "coldarr");
    assert!(oidc.auto_login && !oidc.enabled);
    assert!(
        !fs::read_to_string(site.at("coldarr.yaml"))
            .unwrap()
            .contains("s3cret")
    );

    // A blank secret keeps the saved one, for its own issuer.
    let page = save(&[issuer, client]);
    assert_has(&page, &["saved."]);
    assert_lacks(&page, &[r#"name="client_secret_post" checked"#]);
    assert_eq!(site.server.oidc_settings().client_secret, "s3cret");
    let page = save(&[("issuer_url", "https://evil.example"), client]);
    assert_has(
        &page,
        &[
            "Enter the client secret again for this issuer",
            "https://evil.example",
        ],
    );
    assert_eq!(
        site.server.config().auth.oidc.issuer_url,
        "https://auth.example.com"
    );

    // What isn't enough to sign in with can't be switched on, but stays on the form.
    let page = save(&[("enabled", "on"), issuer]);
    assert_has(
        &page,
        &["client ID is required", r#"name="enabled" checked"#],
    );
    assert!(!site.server.config().auth.oidc.enabled);

    save(&[]);
    assert_eq!(site.server.oidc_settings().client_secret, "s3cret");
}

#[test]
fn clearing_the_oidc_client_removes_what_was_stored() {
    let site = Setup::new().sign_in();
    site.submit("/settings/auth", &[("client_id", "coldarr")]);
    assert!(site.server.connections.get("oidc").is_some());
    site.submit("/settings/auth", &[]);
    assert!(site.server.connections.get("oidc").is_none());

    block(&site, "connections.enc.json");
    let page = site.submit("/settings/auth", &[("client_id", "coldarr")]);
    assert_has(
        &page,
        &["auth settings saved, but storing OIDC secret failed"],
    );
    let page = site.submit("/settings/auth", &[]);
    assert_has(
        &page,
        &["auth settings saved, but removing stored OIDC secret failed"],
    );
    block(&site, "coldarr.yaml");
    let page = site.submit("/settings/auth", &[("required_group", "admins")]);
    assert_has(&page, &["alert-error"]);
    assert_eq!(site.server.config().auth.oidc.required_group, "coldarr");
}

#[test]
fn oidc_settings_from_the_environment_are_read_only() {
    env::testing::set("COLDARR_OIDC_ISSUER_URL", "https://env.example");
    let site = Setup::new().sign_in();
    let page = site.page("/settings/auth");
    assert_has(
        &page,
        &[
            "environment variables and can't be edited here",
            "https://env.example",
            "not set",
        ],
    );
    assert_lacks(&page, &[r#"action="/settings/auth""#]);
    let page = site.submit("/settings/auth", &[("issuer_url", "https://other.example")]);
    assert_has(&page, &["cannot be edited here"]);
    assert_eq!(site.server.config().auth.oidc.issuer_url, "");
}
