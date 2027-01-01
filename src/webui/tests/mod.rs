use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Method, StatusCode};
use tempfile::TempDir;

use super::{ROUTES, Request, Response, Server};
use crate::config::{Config, LabelAction, LabelRule, PolicyConfig};
use crate::env;
use crate::http;
use crate::model::{MediaType, Tier, TierDomain, TierRole};
use crate::mover::Lock;
use crate::secrets::{self, Connection};

mod clients;
mod dashboard;
mod downloads;
mod downloads_settings;
mod fakes;
mod history;
mod listen;
mod media;
mod orphans;
mod plan;
mod scheduler;
mod settings;
mod signin;

use fakes::{Apprise, Qbit, Radarr, movie};

/// A Coldarr with a folder of its own, and a browser that uses it.
struct Site {
    dir: TempDir,
    server: Arc<Server>,
    cookies: RefCell<BTreeMap<String, String>>,
}

/// What a Coldarr starts out with.
struct Setup {
    dir: TempDir,
    config: Config,
    connections: secrets::Store,
}

impl Setup {
    fn new() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_str().unwrap();
        let mut config = Config::with_defaults();
        config.history.path = format!("{folder}/history.json");
        Setup {
            connections: secrets::Store::load_or_create(folder).unwrap(),
            config,
            dir,
        }
    }

    fn at(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().to_string()
    }

    /// Adds a tier with one path, a folder that exists.
    fn tier(&mut self, name: &str, domain: TierDomain, role: TierRole) -> &mut Tier {
        let path = self.at(name);
        std::fs::create_dir_all(&path).unwrap();
        let media = match domain {
            TierDomain::Downloads => Vec::new(),
            _ => vec![MediaType::Movie, MediaType::Tv],
        };
        let cold = role == TierRole::Cold;
        self.config.tiers.push(Tier {
            name: name.into(),
            role,
            paths: vec![path],
            media,
            domain,
            target_used_percent: if cold { 95.0 } else { 0.0 },
            max_used_percent: if cold { 100.0 } else { 0.0 },
            ..Tier::default()
        });
        self.config.tiers.last_mut().unwrap()
    }

    fn connect(&self, app: &str, url: &str) {
        self.connections.set(app, connection(url)).unwrap();
    }

    /// Has notifications sent somewhere they can be read.
    fn apprise(&self) -> Apprise {
        let apprise = Apprise::new();
        self.connect("apprise", &apprise.server.url);
        apprise
    }

    /// A library with room on cold storage, and Radarr with one movie: Movie A, on hot
    /// storage and as good as any to move.
    fn library() -> (Setup, Radarr) {
        let mut setup = Setup::new();
        // Anything not protected is fine to move.
        setup.config.policy = PolicyConfig::default();
        setup.tier("hot", TierDomain::Library, TierRole::Hot);
        setup.tier("cold", TierDomain::Library, TierRole::Cold);
        let radarr = Radarr::new(vec![movie(1, "Movie A", &setup.at("hot"))]);
        setup.connect("radarr", &radarr.server.url);
        setup.settle_fast();
        (setup, radarr)
    }

    /// Downloads only: a download drive, seed storage, qBittorrent, and Radarr to import.
    fn downloads() -> (Setup, Qbit, Radarr) {
        let mut setup = Setup::new();
        setup.tier("ssd", TierDomain::Downloads, TierRole::Hot);
        setup.tier("seed", TierDomain::Downloads, TierRole::Cold);
        let torrents = &mut setup.config.torrents;
        torrents.settle_days = 3;
        torrents.seed_label = "seed".into();
        let labels = [
            ("movies", LabelAction::Move, "radarr"),
            ("manual", LabelAction::Move, ""),
            ("transfer", LabelAction::Ignore, ""),
        ];
        let rule = |(label, action, app): (&str, _, &str)| LabelRule {
            label: label.into(),
            action,
            imported_by: app.into(),
        };
        torrents.labels = labels.map(rule).into();
        let (qbit, radarr) = (Qbit::new(), Radarr::new(Vec::new()));
        setup.connect("qbittorrent", &qbit.server.url);
        setup.connect("radarr", &radarr.server.url);
        setup.settle_fast();
        (setup, qbit, radarr)
    }

    /// A move that lands is confirmed on the first look. One that doesn't is given up on
    /// only after long enough for a busy machine.
    fn settle_fast(&self) {
        env::testing::set("COLDARR_SETTLE_CHECK_INTERVAL", "10ms");
        env::testing::set("COLDARR_SETTLE_STABLE_CHECKS", "1");
        env::testing::set("COLDARR_SETTLE_MAX_WAIT", "5s");
    }

    fn start(self) -> anyhow::Result<Site> {
        let path = self.at("coldarr.yaml");
        let server = Server::new(&path, self.config, self.connections)?;
        Ok(Site {
            dir: self.dir,
            server,
            cookies: RefCell::default(),
        })
    }

    /// Starts Coldarr, and signs in.
    fn sign_in(self) -> Site {
        env::testing::set("COLDARR_PASSWORD", "pw");
        let site = self.start().unwrap();
        let response = site.post("/login", &[("password", "pw")]);
        assert_eq!(location(&response), "/", "{}", text(&response));
        site
    }
}

fn connection(url: &str) -> Connection {
    Connection {
        url: url.into(),
        api_key: "key".into(),
        enabled: true,
        ..Connection::default()
    }
}

impl Site {
    /// Waits for the library's apply to be completely over.
    fn wait_for_moves(&self) {
        let run = self.server.runs.lock().unwrap().library.clone();
        run.expect("no apply started").wait();
    }

    /// Waits for the downloads' apply to be completely over.
    fn wait_for_downloads(&self) {
        let run = self.server.runs.lock().unwrap().downloads.clone();
        run.expect("no apply started").wait();
    }

    /// Changes the live config, as the settings pages would.
    fn configure(&self, change: impl FnOnce(&mut Config)) {
        let change = |config: &mut Config| {
            change(config);
            Ok(())
        };
        self.server.update_config(change).unwrap();
    }

    /// Makes the move history unreadable, which every engine needs.
    fn break_history(&self) {
        std::fs::write(self.at("history.json"), "{").unwrap();
    }

    /// Takes the mover lock, as an apply from the CLI would.
    fn hold_lock(&self) -> Lock {
        Lock::acquire(self.dir.path().to_str().unwrap()).unwrap()
    }

    fn at(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().to_string()
    }

    /// Sends a request with the browser's cookies, and keeps the ones that come back.
    fn send(&self, mut request: Request) -> Response {
        if request.host.is_empty() {
            request.host = "coldarr.test".into();
        }
        for (name, value) in &*self.cookies.borrow() {
            let cookie = HeaderValue::from_str(&format!("{name}={value}")).unwrap();
            request.headers.append(header::COOKIE, cookie);
        }
        let response = self.server.handle(request);
        for cookie in response.headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            self.cookies.borrow_mut().insert(name.into(), value.into());
        }
        response
    }

    fn get(&self, target: &str) -> Response {
        self.send(Request {
            target: target.into(),
            ..Request::default()
        })
    }

    fn post(&self, target: &str, form: &[(&str, &str)]) -> Response {
        self.send(form_request(target, form))
    }

    /// Submits a form, and reads the page that comes back.
    fn submit(&self, target: &str, form: &[(&str, &str)]) -> String {
        let response = self.post(target, form);
        assert_eq!(
            response.status,
            StatusCode::OK,
            "{target}: {}",
            text(&response)
        );
        text(&response)
    }

    /// Reads a page.
    fn page(&self, target: &str) -> String {
        let response = self.get(target);
        assert_eq!(
            response.status,
            StatusCode::OK,
            "{target}: {}",
            text(&response)
        );
        text(&response)
    }
}

fn form_request(target: &str, form: &[(&str, &str)]) -> Request {
    let request = Request {
        method: Method::POST,
        target: target.into(),
        body: http::encode(form).into(),
        ..Request::default()
    };
    with_header(request, "content-type", "application/x-www-form-urlencoded")
}

fn with_header(mut request: Request, name: &'static str, value: &str) -> Request {
    let value = HeaderValue::from_str(value).unwrap();
    request.headers.append(HeaderName::from_static(name), value);
    request
}

fn text(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
}

fn location(response: &Response) -> &str {
    let location = response.headers.get(header::LOCATION);
    location.map_or("", |location| location.to_str().unwrap())
}

#[track_caller]
fn assert_has(page: &str, wanted: &[&str]) {
    for wanted in wanted {
        assert!(page.contains(wanted), "no {wanted:?} in:\n{page}");
    }
}

#[track_caller]
fn assert_lacks(page: &str, unwanted: &[&str]) {
    for unwanted in unwanted {
        assert!(!page.contains(unwanted), "{unwanted:?} in:\n{page}");
    }
}

#[test]
fn only_the_public_routes_open_without_a_session() {
    env::testing::set("COLDARR_PASSWORD", "pw");
    let site = Setup::new().start().unwrap();
    let mut public = Vec::new();
    for route in ROUTES.iter() {
        let target = route.path.replace("{}", "x");
        let request = if route.post {
            form_request(&target, &[])
        } else {
            Request {
                target: target.clone(),
                ..Request::default()
            }
        };
        let response = site.send(request);
        let refused = response.status == StatusCode::UNAUTHORIZED
            || location(&response).starts_with("/login?return_to=");
        if !refused {
            public.push(route.path);
        }
    }
    public.dedup();
    let want = [
        "/healthz",
        "/static/{}",
        "/login",
        "/auth/login",
        "/auth/callback",
        "/auth/logout",
    ];
    assert_eq!(public, want);
    assert_eq!(
        location(&site.get("/no/such/page")),
        "/login?return_to=%2Fno%2Fsuch%2Fpage"
    );
    assert_eq!(
        site.post("/no/such/page", &[]).status,
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn requests_find_their_route() {
    let site = Setup::new().sign_in();
    assert_eq!(text(&site.get("/healthz")), "ok");
    for (target, status) in [
        ("/no/such/page", StatusCode::NOT_FOUND),
        ("/settings/tiers/", StatusCode::NOT_FOUND),
        ("/settings/tiers//edit", StatusCode::NOT_FOUND),
        ("/static/", StatusCode::NOT_FOUND),
        ("/static/..%2Fcoldarr.yaml", StatusCode::NOT_FOUND),
        ("/settings/tiers/%ff/edit", StatusCode::NOT_FOUND),
        ("/settings%2Ftiers", StatusCode::NOT_FOUND),
    ] {
        assert_eq!(site.get(target).status, status, "{target}");
    }
    for (target, page) in [
        ("/settings", "/settings/connections"),
        ("/connections", "/settings/connections"),
        ("/tiers", "/settings/tiers"),
        ("/plan/apply/status", "/plan"),
    ] {
        assert_eq!(location(&site.get(target)), page, "{target}");
    }

    let response = site.post("/settings", &[]);
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers[header::ALLOW], "GET, HEAD");
    let put = Request {
        method: Method::PUT,
        target: "/login".into(),
        ..Request::default()
    };
    assert_eq!(site.send(put).headers[header::ALLOW], "GET, HEAD, POST");
    let head = Request {
        method: Method::HEAD,
        target: "/healthz".into(),
        ..Request::default()
    };
    assert_eq!(site.send(head).status, StatusCode::OK);
}

#[test]
fn every_static_file_is_served() {
    let site = Setup::new().sign_in();
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/static");
    for file in std::fs::read_dir(folder).unwrap() {
        let file = file.unwrap();
        let response = site.get(&format!("/static/{}", file.file_name().to_str().unwrap()));
        assert_eq!(response.status, StatusCode::OK, "{file:?}");
        assert_eq!(
            &*response.body,
            std::fs::read(file.path()).unwrap(),
            "{file:?}"
        );
    }
}

#[test]
fn another_sites_forms_are_refused_first() {
    let site = Setup::new().sign_in();
    let request = form_request("/settings/tiers", &[("name", "hot")]);
    let response = site.send(with_header(request, "sec-fetch-site", "cross-site"));
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.headers["x-frame-options"], "DENY");
}

#[test]
fn state_that_cant_be_read_stops_coldarr() {
    for (file, want) in [
        ("coldarr-linkcache.json", "parsing link cache"),
        ("coldarr-orphans.json", "parsing orphan scan cache"),
        ("coldarr-scheduler.json", "parsing scheduler state"),
    ] {
        let setup = Setup::new();
        std::fs::write(setup.at(file), "{").unwrap();
        let err = format!("{:#}", setup.start().err().unwrap());
        assert!(err.contains(want) && err.contains(file), "{err}");
    }
}

#[test]
fn a_change_that_cant_be_saved_doesnt_happen() {
    let site = Setup::new().sign_in();
    std::fs::create_dir(site.at("coldarr.yaml")).unwrap();
    let page = site.submit("/settings/notifications", &[("tag", "mobile")]);
    assert_has(&page, &["alert-error", "coldarr.yaml"]);
    assert_eq!(site.server.config().notifications.tag, "");
}
