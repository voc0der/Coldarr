//! A small client for qBittorrent's WebUI API (v2) - just enough to inventory
//! torrents, read their labels and trackers, and ask qBittorrent to move,
//! relabel, or remove them. Like [`crate::arrapi`] it holds no policy: what
//! Coldarr should do with a torrent is decided in [`crate::torrents`]. And like
//! Radarr/Sonarr, qBittorrent does the moving itself, so its own record of where
//! each torrent lives never drifts from what's on disk.
//!
//! Authentication comes in three shapes, all optional: an API key (qBittorrent
//! 5.2+), a username and password, or neither, for a WebUI set to skip
//! authentication for Coldarr's address. Sessions are cookies whose name changed
//! in 5.2 (SID, then QBT_SID_<port>), so the client keeps a cookie jar rather
//! than looking for one by name.

mod torrent;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde::de::DeserializeOwned;
use url::Url;

pub use crate::http::StatusError;
use crate::http::{self, Params};
use crate::json::{api_structs, decode};
use torrent::TorrentResource;
pub use torrent::{Torrent, errored, in_flight, paused, seeding};

/// How Coldarr signs in to qBittorrent. An API key wins when set; a username and
/// password are the fallback, and are also used if qBittorrent turns the key down
/// (a version older than 5.2 ignores it).
#[derive(Clone, Default)]
pub struct Auth {
    pub api_key: String,
    pub username: String,
    pub password: String,
}

pub struct Client {
    base_url: String,
    auth: Auth,
    http: http::Client,
    /// Held while signing in, since callers may share one client across threads.
    session: Mutex<Session>,
}

struct Session {
    /// Cleared once qBittorrent has refused the API key, so later requests go
    /// straight to the cookie session instead of failing first.
    use_key: bool,
    /// Records a successful login, so the cookie session is reused rather than
    /// re-established for every request.
    logged_in: bool,
}

/// qBittorrent no longer has the torrent a request named - typically removed
/// between listing and asking about it.
#[derive(Debug)]
pub struct NotFound;

impl fmt::Display for NotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("qbittorrent: torrent not found")
    }
}

impl std::error::Error for NotFound {}

pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.is::<NotFound>()
}

/// qBittorrent would not let Coldarr in. It is never retried on its own:
/// repeating a rejected login is how an address gets banned.
#[derive(Debug)]
pub struct AuthError(String);

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "qBittorrent: {}", self.0)
    }
}

impl std::error::Error for AuthError {}

/// One of qBittorrent's categories.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Category {
    #[serde(deserialize_with = "crate::config::null_default")]
    pub name: String,
    #[serde(deserialize_with = "crate::config::null_default")]
    pub save_path: String,
}

api_structs! { "snake_case";
    struct Tracker {
        url: String,
    }

    struct File {
        name: String,
    }
}

const LOGIN_PATH: &str = "/api/v2/auth/login";

impl Client {
    pub fn new(base_url: &str, auth: Auth) -> Client {
        Client {
            base_url: base_url.trim_end_matches('/').to_string(),
            session: Mutex::new(Session {
                use_key: !auth.api_key.is_empty(),
                logged_in: false,
            }),
            auth,
            http: http::Client::new(Duration::from_secs(30)).with_cookies(),
        }
    }

    /// Performs one HTTP exchange, leaving the status to its callers. A form
    /// makes the request a POST - the only kind of write qBittorrent accepts.
    fn send(
        &self,
        path: &str,
        query: &Params<'_>,
        form: Option<&Params<'_>>,
        with_key: bool,
    ) -> anyhow::Result<http::Response> {
        let mut url = format!("{}{path}", self.base_url);
        if !query.is_empty() {
            url = format!("{url}?{}", http::encode(query));
        }
        // No Origin or Referer: qBittorrent only runs its cross-site check when
        // one of them is present, and a proxy rewriting Host would make an
        // honest one look forged.
        let mut headers = vec![("Content-Type", "application/x-www-form-urlencoded")];
        if with_key {
            headers.push(("X-API-Key", &self.auth.api_key));
        }
        let form = form.map(http::encode);
        let method = method(form.is_some());
        // The operator chooses qBittorrent's address in connection settings, and
        // reaching arbitrary LAN services is intentional.
        self.http
            .send(method, &url, &headers, form.as_deref().map(str::as_bytes))
            .with_context(|| format!("{method} {path}"))
    }

    /// Sends a request, signing in first when the client has a username and no
    /// working API key, and signing in again once if qBittorrent says the session
    /// has lapsed. Returns the body of a 2xx response; anything else is an error.
    fn request(
        &self,
        path: &str,
        query: &Params<'_>,
        form: Option<&Params<'_>>,
    ) -> anyhow::Result<Vec<u8>> {
        let with_key = self.prepare()?;
        let mut response = self.send(path, query, form, with_key)?;

        if matches!(response.status, 401 | 403) {
            if self.auth.username.is_empty() {
                bail!(AuthError(
                    if with_key {
                        "it did not accept the API key (keys need qBittorrent 5.2 or later) - \
                         check the key, or set a username and password instead"
                    } else {
                        "it needs a login - set a username and password (or an API key, on \
                         qBittorrent 5.2+), unless its WebUI is set to skip authentication for \
                         Coldarr's address"
                    }
                    .to_string()
                ));
            }
            self.relogin()?;
            response = self.send(path, query, form, false)?;
        }

        let method = method(form.is_some());
        if response.status == 404 {
            return Err(anyhow!(NotFound).context(format!("{method} {path}")));
        }
        if !response.ok() {
            bail!(status_error(method, path, &response));
        }
        Ok(response.body)
    }

    /// Whether the next request should carry the API key. Signs in first if it
    /// won't and the client has a login to use.
    fn prepare(&self) -> anyhow::Result<bool> {
        let mut session = self.session.lock().unwrap();
        if session.use_key {
            return Ok(true);
        }
        if !self.auth.username.is_empty() && !session.logged_in {
            self.login(&mut session)?;
        }
        Ok(false)
    }

    /// Drops a session qBittorrent has stopped honoring - or an API key it won't
    /// take - and signs in with the username and password instead.
    fn relogin(&self) -> anyhow::Result<()> {
        let mut session = self.session.lock().unwrap();
        session.use_key = false;
        session.logged_in = false;
        self.login(&mut session)
    }

    /// qBittorrent answers a wrong password with 200 and the body "Fails."
    /// (newer builds may use 401), and a banned address with 403.
    fn login(&self, session: &mut Session) -> anyhow::Result<()> {
        let form = [
            ("username", self.auth.username.as_str()),
            ("password", self.auth.password.as_str()),
        ];
        let response = self.send(LOGIN_PATH, &[], Some(&form), false)?;
        let text = response.text();
        match text.trim() {
            text if response.status == 403 => {
                let mut reason = "it has temporarily banned Coldarr's address after too many \
                                  failed logins"
                    .to_string();
                if !text.is_empty() {
                    reason = format!("{reason}: {}", http::truncate(text, 200));
                }
                bail!(AuthError(reason))
            }
            text if response.status == 401 || (response.ok() && text == "Fails.") => {
                bail!(AuthError(
                    "it rejected the username or password".to_string()
                ))
            }
            _ if !response.ok() => bail!(status_error("POST", LOGIN_PATH, &response)),
            _ => {
                session.logged_in = true;
                Ok(())
            }
        }
    }

    fn get<T: DeserializeOwned + Default>(
        &self,
        path: &str,
        query: &Params<'_>,
    ) -> anyhow::Result<T> {
        let body = self.request(path, query, None)?;
        decode(&body).map_err(|e| {
            if body.trim_ascii().starts_with(b"<") {
                anyhow!(
                    "GET {path}: qBittorrent sent back a web page instead of data - is the URL \
                     pointing at qBittorrent's WebUI, and not a login page in front of it?"
                )
            } else {
                anyhow!(e).context(format!("GET {path}: decoding response"))
            }
        })
    }

    fn post(&self, path: &str, form: &Params<'_>) -> anyhow::Result<()> {
        self.request(path, &[], Some(form)).map(drop)
    }

    /// The qBittorrent version (e.g. "v5.0.4") - the connection test, and the
    /// cheapest call that proves the login works.
    pub fn version(&self) -> anyhow::Result<String> {
        let body = self.request("/api/v2/app/version", &[], None)?;
        let version = String::from_utf8_lossy(&body).trim().to_string();
        if version.starts_with('<') {
            bail!(
                "GET /api/v2/app/version: qBittorrent sent back a web page instead of a version - \
                 is the URL pointing at qBittorrent's WebUI, and not a login page in front of it?"
            );
        }
        Ok(version)
    }

    /// Every torrent qBittorrent has.
    pub fn torrents(&self) -> anyhow::Result<Vec<Torrent>> {
        self.list(&[])
    }

    /// Just the named torrents - those qBittorrent still has; a missing hash is
    /// simply absent from the result.
    pub fn torrents_by_hash(&self, hashes: &[String]) -> anyhow::Result<Vec<Torrent>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        self.list(&[("hashes", &hashes.join("|"))])
    }

    fn list(&self, query: &Params<'_>) -> anyhow::Result<Vec<Torrent>> {
        let raw: Vec<TorrentResource> = self.get("/api/v2/torrents/info", query)?;
        Ok(raw.into_iter().map(Torrent::from).collect())
    }

    /// qBittorrent's categories, keyed by name.
    pub fn categories(&self) -> anyhow::Result<BTreeMap<String, Category>> {
        self.get("/api/v2/torrents/categories", &[])
    }

    /// Every tag qBittorrent knows about.
    pub fn tags(&self) -> anyhow::Result<Vec<String>> {
        self.get("/api/v2/torrents/tags", &[])
    }

    /// The host of every tracker the torrent announces to, lower-cased and
    /// de-duplicated. Only hosts ever leave this function: an announce URL
    /// usually carries the account's passkey. A [`NotFound`] error means
    /// qBittorrent no longer has the torrent.
    pub fn tracker_hosts(&self, hash: &str) -> anyhow::Result<Vec<String>> {
        let trackers: Vec<Tracker> = self.get("/api/v2/torrents/trackers", &[("hash", hash)])?;
        let mut seen = HashSet::new();
        Ok(trackers
            .iter()
            .map(|t| tracker_host(&t.url))
            .filter(|host| !host.is_empty() && seen.insert(host.clone()))
            .collect())
    }

    /// The path of each of the torrent's files, relative to its save path. A
    /// [`NotFound`] error means qBittorrent no longer has the torrent.
    pub fn file_names(&self, hash: &str) -> anyhow::Result<Vec<String>> {
        let files: Vec<File> = self.get("/api/v2/torrents/files", &[("hash", hash)])?;
        Ok(files
            .into_iter()
            .map(|f| f.name)
            .filter(|name| !name.is_empty())
            .collect())
    }

    /// Asks qBittorrent to move the torrents' data to `location`. Returns once
    /// qBittorrent has accepted the move; the copy itself carries on inside
    /// qBittorrent, state "moving", and survives Coldarr restarting.
    pub fn set_location(&self, hashes: &[String], location: &str) -> anyhow::Result<()> {
        self.post(
            "/api/v2/torrents/setLocation",
            &[("hashes", &hashes.join("|")), ("location", location)],
        )
    }

    /// Changes the torrents' category, which must already exist - qBittorrent
    /// answers 409 otherwise (see [`Self::create_category`]).
    pub fn set_category(&self, hashes: &[String], category: &str) -> anyhow::Result<()> {
        self.post(
            "/api/v2/torrents/setCategory",
            &[("hashes", &hashes.join("|")), ("category", category)],
        )
    }

    /// Adds a category with no save path of its own, so assigning it to a torrent
    /// never moves that torrent's data by itself.
    pub fn create_category(&self, name: &str) -> anyhow::Result<()> {
        self.post(
            "/api/v2/torrents/createCategory",
            &[("category", name), ("savePath", "")],
        )
    }

    /// Switches Automatic Torrent Management on or off.
    pub fn set_auto_management(&self, hashes: &[String], enable: bool) -> anyhow::Result<()> {
        self.post(
            "/api/v2/torrents/setAutoManagement",
            &[
                ("hashes", &hashes.join("|")),
                ("enable", &enable.to_string()),
            ],
        )
    }

    /// Removes the torrents from qBittorrent, and their data with them when
    /// `delete_files` is true. qBittorrent answers 200 whatever happened, so
    /// callers confirm by listing the torrents again.
    pub fn delete(&self, hashes: &[String], delete_files: bool) -> anyhow::Result<()> {
        self.post(
            "/api/v2/torrents/delete",
            &[
                ("hashes", &hashes.join("|")),
                ("deleteFiles", &delete_files.to_string()),
            ],
        )
    }
}

fn method(has_form: bool) -> &'static str {
    if has_form { "POST" } else { "GET" }
}

fn status_error(method: &str, path: &str, response: &http::Response) -> StatusError {
    StatusError {
        method: method.to_string(),
        path: path.to_string(),
        code: response.status,
        body: response.text(),
    }
}

/// The lower-cased host of a tracker announce URL, or "" for anything that isn't
/// one - qBittorrent lists DHT, PeX and LSD as pseudo-trackers named like
/// "** [DHT] **".
pub fn tracker_host(raw: &str) -> String {
    Url::parse(raw.trim())
        .ok()
        .and_then(|url| {
            let host = url.host_str()?;
            Some(host.trim_matches(['[', ']']).to_lowercase())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
