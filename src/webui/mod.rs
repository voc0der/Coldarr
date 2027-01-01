//! Coldarr's optional web GUI: configure connections and tiers, see current disk usage,
//! preview a move plan, and apply it. It's an alternative front end to the same config,
//! connection store and engine the CLI uses - nothing here is a separate source of truth.

mod auth;
mod auth_settings;
mod connections;
mod dashboard;
mod downloads;
mod downloads_settings;
mod filters;
mod history;
mod links;
mod listen;
mod notifications;
mod oidc;
mod orphans;
mod plan;
mod proxy;
mod removal;
mod runs;
mod scheduler;
mod security;
mod signin_limit;
mod tasks;
#[cfg(test)]
mod tests;
mod tiers;
mod verify;
mod web;

use std::sync::{Arc, LazyLock, Mutex, RwLock};

use hyper::header;
use hyper::{Method, StatusCode};
use percent_encoding::percent_decode_str;

use self::auth::Auth;
pub use self::listen::{ListenOptions, Listener};
use self::oidc::Settings;
use self::runs::Runs;
use self::scheduler::Timings;
use self::tasks::TaskLocks;
use self::verify::Verify;
pub use self::web::{Request, Response};
use crate::config::Config;
use crate::engine::Engine;
use crate::model::TierDomain;
use crate::{linkcache, paths, secrets};

pub struct Server {
    config_path: String,
    config: RwLock<Arc<Config>>,
    connections: secrets::Store,
    auth: Auth,
    link_cache: linkcache::Store,
    orphans: crate::orphans::Store,
    timings: Timings,
    runs: Mutex<Runs>,
    busy: TaskLocks,
    /// The last check started from the History page.
    verify: Mutex<Option<Arc<Verify>>>,
}

impl Server {
    pub fn new(
        config_path: &str,
        config: Config,
        connections: secrets::Store,
    ) -> anyhow::Result<Arc<Server>> {
        let auth = Auth::new(&Settings::load(&config, &connections))?;
        // Beside the config file, which is on the config volume.
        let state = |file: &str| paths::join(&paths::dir(config_path), file);
        Ok(Arc::new(Server {
            config_path: config_path.to_string(),
            config: RwLock::new(Arc::new(config)),
            connections,
            auth,
            link_cache: linkcache::Store::load(&state("coldarr-linkcache.json"))?,
            orphans: crate::orphans::Store::load(&state("coldarr-orphans.json"))?,
            timings: Timings::load(&state("coldarr-scheduler.json"), "scheduler state")?,
            runs: Mutex::default(),
            busy: TaskLocks::default(),
            verify: Mutex::default(),
        }))
    }

    /// Answers one request.
    pub fn handle(self: &Arc<Self>, mut request: Request) -> Response {
        let response = match security::refuse_cross_origin(&request) {
            Some(refusal) => refusal,
            None => self.dispatch(&mut request),
        };
        security::protect(&request, response)
    }

    fn dispatch(self: &Arc<Self>, request: &mut Request) -> Response {
        let path = request.path();
        let found: Vec<(&Route, String)> = ROUTES
            .iter()
            .filter_map(|route| Some((route, route.matches(path)?)))
            .collect();

        // A path nothing answers to is nobody's business but a signed-in user's.
        if !found.first().is_some_and(|(route, _)| route.public)
            && let Some(refusal) = self.turn_away(request)
        {
            return refusal;
        }

        let answers = |route: &Route| match request.method {
            Method::GET | Method::HEAD => !route.post,
            Method::POST => route.post,
            _ => false,
        };
        if let Some((route, param)) = found.iter().find(|(route, _)| answers(route)) {
            request.param = param.clone();
            return (route.handler)(self, request);
        }
        if found.is_empty() {
            return Response::not_found();
        }
        let allowed = |(route, _): &(&Route, _)| if route.post { "POST" } else { "GET, HEAD" };
        let allowed: Vec<&str> = found.iter().map(allowed).collect();
        Response::text(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
            .with_header(header::ALLOW, &allowed.join(", "))
    }

    /// The live config, as it is right now.
    fn config(&self) -> Arc<Config> {
        self.config.read().unwrap().clone()
    }

    /// Changes the live config, and saves it to coldarr.yaml first: a change that's invalid
    /// or can't be saved doesn't happen at all. Changes take turns, so none is lost to
    /// another made at the same time.
    fn update_config(
        &self,
        change: impl FnOnce(&mut Config) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut live = self.config.write().unwrap();
        let mut updated = Config::clone(&live);
        change(&mut updated)?;
        updated.validate(false)?;
        updated.save(&self.config_path)?;
        *live = Arc::new(updated);
        Ok(())
    }

    /// Built for each use, so it always works with the current settings.
    fn engine(&self) -> anyhow::Result<Engine> {
        Engine::new(self.config(), &self.connections)
    }

    /// Whether the download client is connected - what every download-tiering page, setting
    /// and task waits on before it appears, so a library-only setup never sees any of them.
    fn downloads_enabled(&self) -> bool {
        let client = self.config().torrents.client;
        self.connections.effective(client.app()).1 != secrets::Source::None
    }

    fn nav(&self) -> Nav {
        let downloads = self.downloads_enabled();
        let library = |tier: &crate::model::Tier| tier.effective_domain() == TierDomain::Library;
        Nav {
            library: !downloads || self.config().tiers.iter().any(library),
            downloads,
            client: self.config().torrents.client.title(),
        }
    }
}

/// Which parts of the GUI apply to this install: library tiering, download tiering, or
/// both. Pages for the part that doesn't apply stay out of sight.
#[derive(Clone, Copy, Default)]
struct Nav {
    /// Shows the library pages, Plan and History. Only a downloads-only install - with
    /// the download client connected and no library tier - goes without. Radarr or Sonarr being
    /// connected doesn't count: download tiering asks them about imports too.
    library: bool,
    downloads: bool,
    /// The download client's name.
    client: &'static str,
}

/// What a submitted form did, for the page it came from to say.
type Outcome = Option<anyhow::Result<String>>;

type Handler = fn(&Arc<Server>, &Request) -> Response;

#[derive(Clone, Copy)]
struct Route {
    /// Whether it takes a form, rather than shows a page.
    post: bool,
    /// `{}` stands for any one segment.
    path: &'static str,
    /// Whether it's open to anyone, signed in or not.
    public: bool,
    handler: Handler,
}

impl Route {
    /// Matches a request's path, returning what its `{}` stands for.
    fn matches(&self, path: &str) -> Option<String> {
        let (mut wanted, mut segments) = (self.path.split('/'), path.split('/'));
        let mut param = String::new();
        loop {
            match (wanted.next(), segments.next()) {
                (None, None) => return Some(param),
                (Some(wanted), Some(segment)) => {
                    let segment = percent_decode_str(segment).decode_utf8().ok()?;
                    if wanted == "{}" && !segment.is_empty() {
                        param = segment.into_owned();
                    } else if wanted != segment {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }
}

fn get(path: &'static str, handler: Handler) -> Route {
    Route {
        post: false,
        path,
        public: false,
        handler,
    }
}

fn post(path: &'static str, handler: Handler) -> Route {
    Route {
        post: true,
        path,
        public: false,
        handler,
    }
}

fn public(route: Route) -> Route {
    Route {
        public: true,
        ..route
    }
}

/// Every page and form. The first match counts, so a fixed path goes before one with a `{}`.
static ROUTES: LazyLock<Vec<Route>> = LazyLock::new(|| {
    vec![
        public(get("/healthz", |_, _| {
            Response::new(
                StatusCode::OK,
                "text/plain; charset=utf-8",
                b"ok".as_slice(),
            )
        })),
        public(get("/static/{}", |_, r| static_file(&r.param))),
        public(get("/login", |s, r| s.login_page(r))),
        public(post("/login", |s, r| s.password_login(r))),
        public(get("/auth/login", |s, r| s.oidc_login(r))),
        public(get("/auth/callback", |s, r| s.oidc_callback(r))),
        public(get("/auth/logout", |s, r| s.logout(r))),
        get("/", |s, _| s.dashboard()),
        get("/plan", |s, _| s.plan_page()),
        post("/plan/apply", |s, _| s.apply_plan()),
        get("/plan/apply/status/partial", |s, _| s.plan_run_status()),
        get("/downloads", |s, _| s.downloads_page()),
        post("/downloads/apply", |s, _| s.apply_downloads()),
        get("/downloads/apply/status/partial", |s, _| {
            s.downloads_run_partial()
        }),
        post("/downloads/remove", |s, r| s.remove_downloads(r)),
        get("/history", |s, r| s.history_page(r)),
        post("/history/verify", |s, r| s.start_verify(r)),
        get("/history/verify/status", |s, _| s.verify_page()),
        get("/history/verify/status/partial", |s, _| s.verify_status()),
        get("/settings", |_, _| Response::found("/settings/connections")),
        get("/settings/connections", |s, _| s.connections_page(None)),
        post("/settings/connections/media-server", |s, r| {
            s.choose_media_server(r)
        }),
        post("/settings/connections/download-client", |s, r| {
            s.choose_client(r)
        }),
        post("/settings/connections/{}", |s, r| s.save_connection(r)),
        post("/settings/connections/{}/test", |s, r| s.test_connection(r)),
        post("/settings/connections/{}/external-url", |s, r| {
            s.save_external_url(r)
        }),
        post("/settings/connections/{}/delete", |s, r| {
            s.delete_connection(r)
        }),
        get("/settings/tiers", |s, _| s.tiers_page(None)),
        post("/settings/tiers", |s, r| s.create_tier(r)),
        get("/settings/tiers/new", |s, _| s.new_tier_page()),
        get("/settings/tiers/{}/edit", |s, r| s.edit_tier_page(r)),
        post("/settings/tiers/{}", |s, r| s.update_tier(r)),
        post("/settings/tiers/{}/delete", |s, r| s.delete_tier(r)),
        get("/settings/downloads", |s, _| {
            s.downloads_settings_page(None)
        }),
        post("/settings/downloads/moving", |s, r| s.save_moving(r)),
        post("/settings/downloads/labels", |s, r| s.save_labels(r)),
        post("/settings/downloads/seeding", |s, r| s.save_seeding(r)),
        post("/settings/downloads/trackers", |s, r| s.save_tracker(r)),
        post("/settings/downloads/trackers/delete", |s, r| {
            s.delete_tracker(r)
        }),
        post("/settings/downloads/trackers/scan", |s, _| {
            s.scan_trackers()
        }),
        post("/settings/downloads/removal", |s, r| s.save_removal(r)),
        get("/settings/scheduler", |s, _| s.scheduler_page()),
        post("/settings/scheduler/omit-days", |s, r| s.save_omit_days(r)),
        post("/settings/scheduler/{}", |s, r| s.save_schedule(r)),
        post("/settings/scheduler/{}/run", |s, r| s.run_task_now(r)),
        get("/settings/orphans", |s, _| s.orphans_page(None)),
        post("/settings/orphans/scan", |s, _| s.scan_orphans()),
        post("/settings/orphans/delete", |s, r| s.delete_orphan(r)),
        get("/settings/notifications", |s, _| s.notifications_page(None)),
        post("/settings/notifications", |s, r| s.save_notifications(r)),
        post("/settings/notifications/test", |s, r| {
            s.test_notifications(r)
        }),
        post("/settings/notifications/delete", |s, r| {
            s.delete_notifications(r)
        }),
        get("/settings/auth", |s, r| s.auth_page(r)),
        post("/settings/auth", |s, r| s.save_auth(r)),
        // Where these pages used to be, for anyone who bookmarked them.
        get("/connections", |_, _| {
            Response::moved("/settings/connections")
        }),
        get("/tiers", |_, _| Response::moved("/settings/tiers")),
        get("/plan/apply/status", |_, _| Response::moved("/plan")),
    ]
});

fn static_file(name: &str) -> Response {
    macro_rules! files {
        ($($name:literal: $kind:literal,)*) => {
            match name {
                $($name => ($kind, include_bytes!(concat!("../../static/", $name)).as_slice()),)*
                _ => return Response::not_found(),
            }
        };
    }
    let (kind, body) = files! {
        "apple-touch-icon.png": "image/png",
        "favicon-16x16.png": "image/png",
        "favicon-32x32.png": "image/png",
        "favicon.ico": "image/vnd.microsoft.icon",
        "htmx.min.js": "text/javascript; charset=utf-8",
        "icon-192.png": "image/png",
        "icon-512.png": "image/png",
        "oidc-autologin.js": "text/javascript; charset=utf-8",
        "site.webmanifest": "application/manifest+json",
        "style.css": "text/css; charset=utf-8",
    };
    Response::new(StatusCode::OK, kind, body)
}
