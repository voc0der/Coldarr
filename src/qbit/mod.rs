//! A small client for qBittorrent's WebUI API (v2) - see [`crate::downloader`] for what it
//! has to do.
//!
//! Authentication comes in three shapes, all optional: an API key (qBittorrent
//! 5.2+), a username and password, or neither, for a WebUI set to skip
//! authentication for Coldarr's address. Sessions are cookies whose name changed
//! in 5.2 (SID, then QBT_SID_<port>), so the client keeps a cookie jar rather
//! than looking for one by name.

mod torrent;

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde::de::{DeserializeOwned, IgnoredAny};

use crate::downloader::{
    AuthError, Downloader, Label, LabelKind, NotFound, StatusError, Torrent, is_not_found,
    top_level, tracker_hosts,
};
use crate::http::{self, Params};
use crate::json::{api_structs, decode};
use crate::paths;
use torrent::TorrentResource;
pub use torrent::state;

pub const NAME: &str = "qBittorrent";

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
                bail!(denied(if with_key {
                    "it did not accept the API key (keys need qBittorrent 5.2 or later) - check \
                     the key, or set a username and password instead"
                } else {
                    "it needs a login - set a username and password (or an API key, on \
                     qBittorrent 5.2+), unless its WebUI is set to skip authentication for \
                     Coldarr's address"
                }));
            }
            self.relogin()?;
            response = self.send(path, query, form, false)?;
        }

        let method = method(form.is_some());
        if response.status == 404 {
            return Err(anyhow!(NotFound(NAME)).context(format!("{method} {path}")));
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
                bail!(denied(&reason))
            }
            text if response.status == 401 || (response.ok() && text == "Fails.") => {
                bail!(denied("it rejected the username or password"))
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

    fn list(&self, query: &Params<'_>) -> anyhow::Result<Vec<Torrent>> {
        let raw: Vec<TorrentResource> = self.get("/api/v2/torrents/info", query)?;
        Ok(raw.into_iter().map(Torrent::from).collect())
    }

    /// qBittorrent's categories, keyed by name.
    fn categories(&self) -> anyhow::Result<BTreeMap<String, IgnoredAny>> {
        self.get("/api/v2/torrents/categories", &[])
    }

    /// The path of each of the torrent's files, relative to its save path. A
    /// [`NotFound`] error means qBittorrent no longer has the torrent.
    fn file_names(&self, hash: &str) -> anyhow::Result<Vec<String>> {
        let files: Vec<File> = self.get("/api/v2/torrents/files", &[("hash", hash)])?;
        Ok(files.into_iter().map(|f| f.name).collect())
    }
}

impl Downloader for Client {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> anyhow::Result<String> {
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

    fn torrents(&self) -> anyhow::Result<Vec<Torrent>> {
        self.list(&[])
    }

    fn torrents_by_hash(&self, hashes: &[String]) -> anyhow::Result<Vec<Torrent>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        self.list(&[("hashes", &hashes.join("|"))])
    }

    fn labels(&self) -> anyhow::Result<Vec<Label>> {
        let categories = self.categories()?;
        let tags: Vec<String> = self.get("/api/v2/torrents/tags", &[])?;
        let categories = categories.into_keys().map(|name| Label {
            name,
            kind: LabelKind::Category,
        });
        let tags = tags.into_iter().map(|name| Label {
            name,
            kind: LabelKind::Tag,
        });
        Ok(categories.chain(tags).collect())
    }

    fn tracker_hosts(&self, hash: &str) -> anyhow::Result<Vec<String>> {
        let trackers: Vec<Tracker> = self.get("/api/v2/torrents/trackers", &[("hash", hash)])?;
        Ok(tracker_hosts(trackers.iter().map(|t| t.url.as_str())))
    }

    /// Each torrent's content path. One saved with no folder of its own (qBittorrent's
    /// "Don't create subfolder" layout) reports its save folder as its content, which would
    /// claim everything else in that folder too, so for those the top-level entries of its
    /// actual files count instead.
    fn occupied_paths(&self) -> anyhow::Result<Vec<String>> {
        let mut occupied = Vec::new();
        for t in self.torrents()? {
            if t.content_path.is_empty() {
                continue;
            }
            let save = paths::clean(&t.save_path);
            if paths::clean(&t.content_path) != save {
                occupied.push(t.content_path);
                continue;
            }
            let names = match self.file_names(&t.hash) {
                Ok(names) => names,
                Err(err) if is_not_found(&err) => continue, // removed since it was listed
                Err(err) => return Err(err.context(format!("fetching the files of {:?}", t.name))),
            };
            let tops = top_level(names.iter().map(String::as_str));
            occupied.extend(tops.into_iter().map(|top| paths::join(&save, top)));
        }
        Ok(occupied)
    }

    fn set_location(&self, hashes: &[String], location: &str) -> anyhow::Result<()> {
        self.post(
            "/api/v2/torrents/setLocation",
            &[("hashes", &hashes.join("|")), ("location", location)],
        )
    }

    /// Sets the torrents' category. One it creates has no save path of its own, so assigning
    /// it to a torrent never moves that torrent's data by itself.
    fn set_label(&self, hashes: &[String], label: &str) -> anyhow::Result<()> {
        let categories = self
            .categories()
            .context("reading qBittorrent's categories")?;
        if !categories.contains_key(label) {
            self.post(
                "/api/v2/torrents/createCategory",
                &[("category", label), ("savePath", "")],
            )
            .with_context(|| format!("creating the {label:?} category"))?;
        }
        self.post(
            "/api/v2/torrents/setCategory",
            &[("hashes", &hashes.join("|")), ("category", label)],
        )
    }

    fn disable_auto_management(&self, hashes: &[String]) -> anyhow::Result<()> {
        self.post(
            "/api/v2/torrents/setAutoManagement",
            &[("hashes", &hashes.join("|")), ("enable", "false")],
        )
    }

    /// qBittorrent answers 200 whatever happened.
    fn delete(&self, hashes: &[String], delete_files: bool) -> anyhow::Result<()> {
        self.post(
            "/api/v2/torrents/delete",
            &[
                ("hashes", &hashes.join("|")),
                ("deleteFiles", &delete_files.to_string()),
            ],
        )
    }
}

fn denied(reason: &str) -> AuthError {
    AuthError {
        client: NAME,
        reason: reason.to_string(),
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

#[cfg(test)]
mod tests;
