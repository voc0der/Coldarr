//! Who may use the web GUI: a session per signed-in browser, handed out for the password,
//! or for a sign-in with an OpenID Connect provider. A user a trusted reverse proxy signed
//! in needs no session: the proxy vouches for each request.

use std::collections::HashMap;
use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context as _, ensure};
use askama::Template;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hyper::header::{self, HeaderName};
use hyper::{Method, StatusCode};
use percent_encoding::percent_decode_str;
use subtle::ConstantTimeEq as _;
use url::{Url, form_urlencoded};

use super::Server;
use super::oidc::{Exchange, Provider, Settings};
use super::signin_limit::{self, Client, SignInLimiter, Verdict};
use super::web::{Request, Response};
use crate::env;
use crate::logf;
use crate::secrets::random_bytes;

const SESSION_COOKIE: &str = "coldarr_session";
/// Ties an OIDC sign-in to the browser that started it.
const BROWSER_COOKIE: &str = "coldarr_oidc";
const SESSION_LIFE: Duration = Duration::from_hours(12);
const LOGIN_LIFE: Duration = Duration::from_mins(10);
/// Bounds the OIDC sign-ins kept in flight: anyone can start one. Past it, the oldest is
/// dropped and has to start again.
const MOST_LOGINS: usize = 10_000;
/// The longest path a sign-in returns to. None of Coldarr's own pages comes near it.
const LONGEST_RETURN: usize = 2048;

/// Who is signed in, and who is on their way.
#[derive(Default)]
pub struct Auth {
    /// Gates the GUI while OIDC is disabled, so it's never open to everyone just because
    /// nobody set OIDC up. Read once, at startup - `None` when OIDC was enabled then.
    pub(super) password: Option<String>,
    limiter: SignInLimiter,
    pub(super) state: Mutex<State>,
}

#[derive(Default)]
pub(super) struct State {
    /// Each session's ID, and when it ends.
    pub(super) sessions: HashMap<String, Instant>,
    /// OIDC sign-ins waiting for the provider's answer, by the state sent along.
    pub(super) logins: HashMap<String, Login>,
}

pub(super) struct Login {
    pub(super) verifier: String,
    pub(super) nonce: String,
    pub(super) return_to: String,
    /// The address the provider was asked to send the browser back to. Redeeming the code
    /// repeats it, wherever the answer arrives.
    pub(super) redirect_uri: String,
    /// The browser's [`BROWSER_COOKIE`]: only the one that started a sign-in can finish it.
    pub(super) browser: String,
    pub(super) expires: Instant,
}

impl Auth {
    /// `oidc` is what's in effect at startup.
    pub fn new(oidc: &Settings) -> anyhow::Result<Auth> {
        let password = if oidc.oidc.enabled {
            if oidc.oidc.redirect_url.is_empty() {
                // A Host header can name anything, so an identity provider that matches
                // redirect URIs loosely could send a sign-in elsewhere.
                logf!(
                    "auth: OIDC sign-ins build their callback address from each request's Host header - set COLDARR_OIDC_REDIRECT_URL, or the Redirect URL under Settings > Auth, to Coldarr's public address"
                );
            }
            None
        } else {
            Some(match configured_password()? {
                Some(password) => password,
                None => generate_password(),
            })
        };
        Ok(Auth {
            password,
            ..Auth::default()
        })
    }

    fn signed_in(&self, request: &Request) -> bool {
        if request.user.is_some() {
            return true;
        }
        let Some(id) = request.cookie(&cookie_name(request, SESSION_COOKIE)) else {
            return false;
        };
        let state = self.state.lock().unwrap();
        state
            .sessions
            .get(id)
            .is_some_and(|ends| Instant::now() <= *ends)
    }

    /// Starts a session, returning its ID.
    fn open_session(&self) -> String {
        let id = token();
        let mut state = self.state.lock().unwrap();
        state.sweep();
        state
            .sessions
            .insert(id.clone(), Instant::now() + SESSION_LIFE);
        id
    }

    /// Keeps a sign-in until the provider answers.
    fn keep(&self, key: String, login: Login) {
        let mut state = self.state.lock().unwrap();
        state.sweep();
        state.logins.insert(key, login);
        if state.logins.len() > MOST_LOGINS {
            let oldest = state.logins.values().map(|login| login.expires).min();
            state
                .logins
                .retain(|_, login| Some(login.expires) != oldest);
        }
    }

    /// Hands over the sign-in `key` names, once, to the browser that started it. Another
    /// browser's attempt leaves it alone: a link someone else made can't cancel it.
    fn take(&self, key: &str, browser: Option<&str>) -> Option<Login> {
        let mut state = self.state.lock().unwrap();
        state.sweep();
        let started = state.logins.get(key)?.browser.as_bytes();
        if !bool::from(started.ct_eq(browser?.as_bytes())) {
            return None;
        }
        state.logins.remove(key)
    }
}

impl State {
    fn sweep(&mut self) {
        let now = Instant::now();
        self.sessions.retain(|_, ends| now <= *ends);
        self.logins.retain(|_, login| now <= login.expires);
    }
}

/// The password the GUI is set up with: from COLDARR_PASSWORD_FILE, a Docker secret or a
/// mounted file, or else COLDARR_PASSWORD.
fn configured_password() -> anyhow::Result<Option<String>> {
    let path = env::get("COLDARR_PASSWORD_FILE");
    let path = path.trim();
    if !path.is_empty() {
        let password = fs::read_to_string(path)
            .with_context(|| format!("reading COLDARR_PASSWORD_FILE {path}"))?;
        // Mounted secrets commonly end in a newline.
        let password = password.trim();
        ensure!(
            !password.is_empty(),
            "COLDARR_PASSWORD_FILE {path} is empty"
        );
        return Ok(Some(password.to_string()));
    }
    let password = env::get("COLDARR_PASSWORD").trim().to_string();
    Ok(Some(password).filter(|password| !password.is_empty()))
}

/// Makes up a password for this run and logs it, the one place it can be read. One that
/// was configured is never logged.
fn generate_password() -> String {
    let password: String = random_bytes::<32>()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    logf!("======================================================================");
    logf!("OIDC is disabled and COLDARR_PASSWORD/COLDARR_PASSWORD_FILE aren't set -");
    logf!("generated a random password for this run. It will NOT persist: a new one");
    logf!("is generated every restart. Set COLDARR_PASSWORD (or COLDARR_PASSWORD_FILE");
    logf!("to read it from a mounted file/docker secret) for a stable password.");
    logf!("");
    // The log is the only place this run's password can be read.
    // codeql[rust/cleartext-logging]
    logf!("    password: {password}");
    logf!("======================================================================");
    password
}

/// The nav-less page a browser without a session gets.
#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage<'a> {
    error: Option<String>,
    signed_out: bool,
    sign_in: SignIn<'a>,
}

enum SignIn<'a> {
    Password { return_to: &'a str },
    Provider { url: String, auto: bool },
}

impl Server {
    /// The answer to a request for a page that needs a session it doesn't have.
    pub(super) fn turn_away(&self, request: &Request) -> Option<Response> {
        // Whether OIDC is set up right makes no difference to someone who isn't using it.
        if request.user.is_some() {
            return None;
        }
        let settings = self.oidc_settings();
        if settings.oidc.enabled
            && let Err(err) = settings.validate()
        {
            return Some(not_ready(&err));
        }
        if self.auth.signed_in(request) {
            return None;
        }

        // An htmx request (a status poll, a "Test connection" button) would follow a plain
        // redirect by itself and swap the whole login page into a corner of the current
        // one. HX-Redirect moves the browser itself there, to return afterwards to the page
        // that made the request rather than to the part it asked for.
        const HX_REDIRECT: HeaderName = HeaderName::from_static("hx-redirect");
        let refusal = Response::text(StatusCode::UNAUTHORIZED, "authentication required");
        Some(if request.header("hx-request") == "true" {
            let page = Url::parse(request.header("hx-current-url"));
            let page = page.map(|page| match page.query() {
                Some(query) => format!("{}?{query}", page.path()),
                None => page.path().to_string(),
            });
            refusal.with_header(HX_REDIRECT, &login_path(&page.unwrap_or_default()))
        } else if matches!(request.method, Method::GET | Method::HEAD) {
            Response::found(&login_path(&request.target))
        } else {
            refusal
        })
    }

    pub(super) fn login_page(&self, request: &Request) -> Response {
        let return_to = request.query("return_to").unwrap_or_default();
        let return_to = clean_return_to(&return_to);
        if self.auth.signed_in(request) {
            return Response::found(return_to);
        }

        let signed_out = request.query("signed_out").is_some();
        let settings = self.oidc_settings();
        if !settings.oidc.enabled {
            let sign_in = SignIn::Password { return_to };
            return Response::page(&LoginPage {
                error: None,
                signed_out,
                sign_in,
            });
        }
        let error = settings.validate().err().map(|err| format!("{err:#}"));
        // Auto-login starts from this page however the browser got here - a protected
        // page's redirect, a bookmark, an installed app's start URL - except straight after
        // signing out, which would otherwise sign the user straight back in through the
        // provider's still-live session.
        //
        // It deliberately goes through this rendered page, never a redirect chain:
        // committing a same-origin Coldarr document before leaving for the provider keeps
        // the page that opened Coldarr from being the browser's triggering principal, which
        // made Firefox apply Local Network Access checks to a private OIDC callback.
        let sign_in = SignIn::Provider {
            url: format!("/auth/login?{}", return_query(return_to)),
            auto: settings.oidc.auto_login && !signed_out,
        };
        Response::page(&LoginPage {
            error,
            signed_out,
            sign_in,
        })
    }

    /// Signs in with the password, which only counts while OIDC is disabled. Failed
    /// attempts are logged and limited per client.
    pub(super) fn password_login(&self, request: &Request) -> Response {
        if self.oidc_settings().oidc.enabled {
            return Response::found("/login");
        }
        let return_to = request.field("return_to");
        let return_to = clean_return_to(&return_to);
        let retry = |error: &str| {
            let sign_in = SignIn::Password { return_to };
            Response::page(&LoginPage {
                error: Some(error.into()),
                signed_out: false,
                sign_in,
            })
        };

        let address = match request.client {
            Some(address) => address.to_string(),
            None => "an unknown address".to_string(),
        };
        let client = Client::from(request.client);
        if let Verdict::Refused { report } = self.auth.limiter.attempt(client, Instant::now()) {
            if report {
                logf!("auth: refusing password sign-ins from {address}: too many failed attempts");
            }
            return retry("Too many failed sign-in attempts. Wait 15 minutes and try again.")
                .with_status(StatusCode::TOO_MANY_REQUESTS)
                .with_header(
                    header::RETRY_AFTER,
                    &signin_limit::WINDOW.as_secs().to_string(),
                );
        }

        let attempt = request.field("password");
        let right = |password: &String| password.as_bytes().ct_eq(attempt.as_bytes()).into();
        if !self.auth.password.as_ref().is_some_and(right) {
            logf!("auth: wrong password from {address}");
            return retry("Incorrect password.");
        }
        self.auth.limiter.forget(client);
        logf!("auth: signed in with the password from {address}");
        self.start_session(request, return_to)
    }

    /// Sends the browser to the identity provider.
    pub(super) fn oidc_login(&self, request: &Request) -> Response {
        let settings = self.oidc_settings();
        if !settings.oidc.enabled {
            return Response::found("/");
        }
        if let Err(err) = settings.validate() {
            return not_ready(&err);
        }

        // The state only proves an answer belongs to a sign-in Coldarr started; the browser
        // cookie proves it's this browser's. Without it, the answer to a sign-in someone
        // started in their own browser would sign whoever opened it in as them. Sign-ins
        // started together in several tabs share it.
        let browser = oidc_browser(request).map_or_else(token, str::to_string);
        let state = token();
        let login = Login {
            verifier: token(),
            nonce: token(),
            return_to: clean_return_to(&request.query("return_to").unwrap_or_default()).into(),
            redirect_uri: redirect_uri(request, &settings),
            browser: browser.clone(),
            expires: Instant::now() + LOGIN_LIFE,
        };
        let url = Provider::discover(&settings)
            .and_then(|provider| provider.sign_in_url(&state, &login.exchange("")));
        let url = match url {
            Ok(url) => url,
            Err(err) => return Response::text(StatusCode::BAD_GATEWAY, &format!("{err:#}")),
        };
        self.auth.keep(state, login);
        // SameSite=Lax, unlike Strict, comes back on the provider's redirect.
        let cookie = self.cookie(request, BROWSER_COOKIE, &browser, LOGIN_LIFE);
        Response::found(&url).with_header(header::SET_COOKIE, &cookie)
    }

    /// Takes the browser back from the identity provider.
    pub(super) fn oidc_callback(&self, request: &Request) -> Response {
        let settings = self.oidc_settings();
        if !settings.oidc.enabled {
            return Response::found("/");
        }
        if let Err(err) = settings.validate() {
            return not_ready(&err);
        }

        // The state comes first: until it matches a sign-in this browser started, nothing
        // here is the provider's answer to it - an error message included, so a link can't
        // put its own words on this page.
        let state = request.query("state").unwrap_or_default();
        let Some(login) = self.auth.take(&state, oidc_browser(request)) else {
            return Response::text(
                StatusCode::BAD_REQUEST,
                "OIDC login state is missing or expired. Start the sign-in again, in this browser and from the address your identity provider sends you back to.",
            );
        };
        let given = |name: &str| request.query(name).filter(|value| !value.is_empty());
        if let Some(error) = given("error") {
            let message = format!("OIDC provider refused the sign-in: {error}");
            return Response::text(StatusCode::UNAUTHORIZED, &message);
        }
        let Some(code) = given("code") else {
            let message = "OIDC callback did not include an authorization code";
            return Response::text(StatusCode::BAD_REQUEST, message);
        };

        let provider = match Provider::discover(&settings) {
            Ok(provider) => provider,
            Err(err) => return Response::text(StatusCode::BAD_GATEWAY, &format!("{err:#}")),
        };
        match provider.finish(&login.exchange(&code)) {
            Ok(()) => self.start_session(request, &login.return_to),
            Err(refusal) => Response::text(refusal.status, &refusal.reason),
        }
    }

    pub(super) fn logout(&self, request: &Request) -> Response {
        if let Some(id) = request.cookie(&cookie_name(request, SESSION_COOKIE)) {
            self.auth.state.lock().unwrap().sessions.remove(id);
        }
        let cookie = self.cookie(request, SESSION_COOKIE, "", Duration::ZERO);
        Response::found("/login?signed_out=1").with_header(header::SET_COOKIE, &cookie)
    }

    fn start_session(&self, request: &Request, return_to: &str) -> Response {
        let id = self.auth.open_session();
        let cookie = self.cookie(request, SESSION_COOKIE, &id, SESSION_LIFE);
        Response::found(return_to).with_header(header::SET_COOKIE, &cookie)
    }

    /// The OIDC settings in effect right now.
    pub(super) fn oidc_settings(&self) -> Settings {
        Settings::load(&self.config(), &self.connections)
    }

    fn cookie(&self, request: &Request, name: &str, value: &str, life: Duration) -> String {
        let name = cookie_name(request, name);
        let life = life.as_secs();
        // Plain HTTP on a LAN is supported, and a browser drops a Secure cookie there.
        let secure = if is_https(request, &self.oidc_settings()) {
            "; Secure"
        } else {
            ""
        };
        format!("{name}={value}; Path=/; Max-Age={life}; HttpOnly; SameSite=Lax{secure}")
    }
}

impl Login {
    fn exchange<'a>(&'a self, code: &'a str) -> Exchange<'a> {
        Exchange {
            code,
            verifier: &self.verifier,
            redirect_uri: &self.redirect_uri,
            nonce: &self.nonce,
        }
    }
}

fn not_ready(err: &anyhow::Error) -> Response {
    let message = format!("OIDC auth is enabled but not ready: {err:#}");
    Response::text(StatusCode::SERVICE_UNAVAILABLE, &message)
}

/// Where the provider sends the browser back to.
fn redirect_uri(request: &Request, settings: &Settings) -> String {
    if !settings.oidc.redirect_url.is_empty() {
        return settings.oidc.redirect_url.clone();
    }
    let scheme = if request.https { "https" } else { "http" };
    format!("{scheme}://{}/auth/callback", request.host)
}

fn is_https(request: &Request, settings: &Settings) -> bool {
    let public = settings.oidc.redirect_url.to_ascii_lowercase();
    request.https || (settings.oidc.enabled && public.starts_with("https://"))
}

/// A cookie gets the __Host- prefix when the request came over HTTPS, to Coldarr itself or
/// by a trusted proxy's account. A browser takes such a cookie only over HTTPS, from this
/// host alone, for the whole site, so neither a sibling subdomain nor a plain-HTTP response
/// can plant one or hide it. It goes by how the request came, never by settings, so changing
/// them never changes which cookie a request reads.
fn cookie_name(request: &Request, name: &str) -> String {
    if request.https {
        format!("__Host-{name}")
    } else {
        name.to_string()
    }
}

/// The request's [`BROWSER_COOKIE`], if it's one Coldarr could have made.
fn oidc_browser(request: &Request) -> Option<&str> {
    let value = request.cookie(&cookie_name(request, BROWSER_COOKIE))?;
    let bytes = URL_SAFE_NO_PAD.decode(value).ok()?;
    (bytes.len() == 32).then_some(value)
}

/// Something nobody can guess: a session ID, or what an OIDC sign-in is recognised by.
fn token() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<32>())
}

fn login_path(return_to: &str) -> String {
    format!("/login?{}", return_query(clean_return_to(return_to)))
}

fn return_query(return_to: &str) -> String {
    form_urlencoded::Serializer::new(String::new())
        .append_pair("return_to", return_to)
        .finish()
}

/// Where to go after signing in: `raw` if it's one of Coldarr's own pages, or else the
/// dashboard. Anyone can put anything in a link to the login page.
pub fn clean_return_to(raw: &str) -> &str {
    let mut chars = raw.chars();
    // A path on this site. Browsers read "//host" as another site's address, and "/\host"
    // the same way.
    let local = chars.next() == Some('/') && !matches!(chars.next(), Some('/' | '\\'));
    // Neither belongs in a URL, and browsers drop or rewrite both.
    let plain = !raw.contains(|c: char| c == '\\' || c.is_ascii_control());
    if !local || !plain || raw.len() > LONGEST_RETURN {
        return "/";
    }
    let path = raw.split(['?', '#']).next().unwrap_or_default();
    let path = percent_decode_str(path).decode_utf8_lossy();
    if path.starts_with("/auth/") || path == "/login" {
        "/"
    } else {
        raw
    }
}
