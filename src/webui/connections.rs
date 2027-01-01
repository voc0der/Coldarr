use anyhow::{anyhow, bail, ensure};
use askama::Template;
use hyper::StatusCode;
use url::Url;

use super::web::{Request, Response};
use super::{Nav, Outcome, Server};
use crate::config::{DownloadClient, MediaServer};
use crate::conncheck;
use crate::secrets::{
    self, Connection, Source, key_name, takes_api_key, takes_password, takes_username,
};

#[derive(Template)]
#[template(path = "connections.html")]
struct ConnectionsPage {
    nav: Nav,
    outcome: Outcome,
    pickers: [Picker; 2],
    rows: Vec<Row>,
}

/// A choice between apps of which Coldarr works with one at a time.
struct Picker {
    title: &'static str,
    hint: &'static str,
    label: &'static str,
    /// Where the choice is posted to, and the field it's in.
    path: &'static str,
    field: &'static str,
    /// Each app, and its name.
    choices: Vec<(&'static str, &'static str)>,
    /// The app in use, whose connection follows the picker.
    chosen: &'static str,
}

/// One app's connection, as the page shows it.
struct Row {
    app: &'static str,
    /// What's in effect, wherever it came from.
    conn: Connection,
    /// Set through environment variables, which the page can't change.
    locked: bool,
    external_url: String,
    /// The media server or download client in use instead, for one that isn't.
    unused_for: Option<&'static str>,
}

impl Row {
    fn port(&self) -> u16 {
        match self.app {
            "radarr" => 7878,
            "sonarr" => 8989,
            "lidarr" => 8686,
            "jellyfin" => 8096,
            "plex" => 32400,
            "deluge" => 8112,
            "transmission" => 9091,
            _ => 8080,
        }
    }

    /// What Coldarr uses the app for, where that isn't obvious.
    fn hint(&self) -> Option<&'static str> {
        match self.app {
            "lidarr" => Some(
                "Optional. Coldarr doesn't move music libraries - it only asks Lidarr whether a music download has been imported before moving that download off the download drive.",
            ),
            "plex" => Some(
                "Optional. Plex is told where a title is after a move, and everything in a Plex collection named Favorites is kept on hot storage.",
            ),
            _ if self.takes_password() => Some(
                "Optional. Lets Coldarr move finished downloads from the download drive to seed storage once they've settled, and remove them once their trackers' seeding requirements are met - see Settings > Downloads.",
            ),
            _ => None,
        }
    }

    fn takes_api_key(&self) -> bool {
        takes_api_key(self.app)
    }

    /// What the key's field is labeled.
    fn key_label(&self) -> &'static str {
        if self.app == "plex" {
            "Token"
        } else {
            "API key"
        }
    }

    fn takes_username(&self) -> bool {
        takes_username(self.app)
    }

    /// Only the download clients do, and every one of them can do without its credentials.
    fn takes_password(&self) -> bool {
        takes_password(self.app)
    }

    /// Whether the Links column on Plan and History can link into the app, which is all an
    /// External URL is for.
    fn has_links(&self) -> bool {
        matches!(self.app, "radarr" | "sonarr" | "jellyfin" | "plex")
    }

    fn env_vars(&self) -> Vec<String> {
        secrets::env_vars(self.app)
    }
}

/// What a "Test" button gets back: what worked, or why it didn't.
#[derive(Template)]
#[template(path = "partials/test_result.html")]
pub struct TestResult(pub anyhow::Result<String>);

impl Server {
    pub(super) fn connections_page(&self, outcome: Outcome) -> Response {
        let config = self.config();
        let (server, client) = (config.media_server, config.torrents.client);
        let unused_for = |app| {
            let in_use = if MediaServer::of(app).is_some() {
                (server.app(), server.title())
            } else if DownloadClient::of(app).is_some() {
                (client.app(), client.title())
            } else {
                return None;
            };
            (app != in_use.0).then_some(in_use.1)
        };
        let row = |app| {
            let (conn, source) = self.connections.effective(app);
            // The external URL has no environment variable, so it's read from what's
            // stored, whether or not there's enough there to connect with.
            let stored = self.connections.get(app).unwrap_or_default();
            let external_url = stored.external_url;
            Row {
                app,
                conn,
                locked: source == Source::Env,
                external_url,
                unused_for: unused_for(app),
            }
        };
        // One that's neither in use nor connected is only in its picker.
        let shown = |row: &Row| row.unused_for.is_none() || !row.conn.url.is_empty();
        let rows = conncheck::APPS.into_iter().map(row).filter(shown).collect();
        Response::page(&ConnectionsPage {
            nav: self.nav(),
            outcome,
            pickers: [
                Picker {
                    title: "Media server",
                    hint: "Coldarr works with one media server at a time. Pick it here, then set up its connection below.",
                    label: "Server",
                    path: "media-server",
                    field: "server",
                    choices: MediaServer::ALL.map(|s| (s.app(), s.title())).into(),
                    chosen: server.app(),
                },
                Picker {
                    title: "Download client",
                    hint: "Coldarr works with the downloads of one client at a time. Pick it here, then set up its connection below.",
                    label: "Client",
                    path: "download-client",
                    field: "client",
                    choices: DownloadClient::ALL.map(|c| (c.app(), c.title())).into(),
                    chosen: client.app(),
                },
            ],
            rows,
        })
    }

    /// Changes which media server Coldarr works with. The connections themselves stay.
    pub(super) fn choose_media_server(&self, request: &Request) -> Response {
        let choose = || {
            let server = MediaServer::of(&request.field("server"))
                .ok_or_else(|| anyhow!("unknown media server"))?;
            self.update_config(|config| {
                config.media_server = server;
                Ok(())
            })?;
            Ok(format!("Media server set to {}.", server.title()))
        };
        self.connections_page(Some(choose()))
    }

    /// Changes which download client Coldarr works with. The connections themselves stay.
    pub(super) fn choose_client(&self, request: &Request) -> Response {
        let choose = || {
            let client = DownloadClient::of(&request.field("client"))
                .ok_or_else(|| anyhow!("unknown download client"))?;
            self.update_config(|config| {
                config.torrents.client = client;
                Ok(())
            })?;
            Ok(format!("Download client set to {}.", client.title()))
        };
        self.connections_page(Some(choose()))
    }

    /// Runs one form's change to an app's connection, and shows the page with the outcome.
    fn change_connection(
        &self,
        request: &Request,
        change: impl FnOnce(&str) -> anyhow::Result<String>,
    ) -> Response {
        let app = &request.param;
        if !conncheck::valid(app) {
            return Response::text(StatusCode::NOT_FOUND, "unknown app");
        }
        self.connections_page(Some(change(app)))
    }

    pub(super) fn save_connection(&self, request: &Request) -> Response {
        self.change_connection(request, |app| {
            // Saved over what's already stored rather than replacing it, so the external
            // URL - which has its own form - survives.
            let mut conn = self.connections.get(app).unwrap_or_default();
            let saved = conn.clone();
            conn.url = request.trimmed("url");
            ensure!(!conn.url.is_empty(), "URL is required");
            conn.enabled = app != "jellyfin" || request.checked("enabled");
            conn.username = request.trimmed("username");
            fill_secrets(app, &mut conn, request, &saved)?;
            ensure!(
                !conn.api_key.is_empty() || takes_password(app),
                "The {} is required",
                key_name(app)
            );
            self.connections.set(app, conn)?;
            Ok(format!("{app} connection saved."))
        })
    }

    /// Saves just the external URL, which isn't locked by environment variables and needs
    /// no validating: it only builds links for the browser, and blank means "use the URL
    /// above".
    pub(super) fn save_external_url(&self, request: &Request) -> Response {
        self.change_connection(request, |app| {
            let mut conn = self.connections.get(app).unwrap_or_default();
            conn.external_url = request.trimmed("external_url");
            self.connections.set(app, conn)?;
            Ok(format!("{app} external URL saved."))
        })
    }

    pub(super) fn delete_connection(&self, request: &Request) -> Response {
        self.change_connection(request, |app| {
            self.connections.delete(app)?;
            Ok(format!("{app} connection removed."))
        })
    }

    pub(super) fn test_connection(&self, request: &Request) -> Response {
        let app = request.param.as_str();
        if !conncheck::valid(app) {
            return Response::text(StatusCode::NOT_FOUND, "unknown app");
        }
        // Blank fields fall back to what's in effect, so this also works for an app that's
        // already set up without retyping the key. A login is only borrowed when the form
        // didn't have one at all: a username field submitted empty means "test without
        // signing in".
        let (effective, _) = self.connections.effective(app);
        let mut conn = Connection {
            url: request.trimmed("url"),
            username: request.submitted("username").map_or_else(
                || effective.username.clone(),
                |username| username.trim().to_string(),
            ),
            ..Connection::default()
        };
        if conn.url.is_empty() {
            conn.url.clone_from(&effective.url);
        }
        let result = fill_secrets(app, &mut conn, request, &effective).and_then(|()| {
            if takes_password(app) {
                ensure!(!conn.url.is_empty(), "URL is required to test");
            } else if conn.url.is_empty() || conn.api_key.is_empty() {
                bail!("URL and {} are required to test", key_name(app));
            }
            Ok(format!(
                "Connected - version {}",
                conncheck::test(app, &conn)?
            ))
        });
        Response::page(&TestResult(result))
    }
}

/// Fills in a form's API key and password. The page never shows a saved one, so a field left
/// blank means the saved one stays - but only for the URL it was saved for. Any other needs
/// it typed in again: otherwise a session alone - a borrowed browser, a script injected into
/// a page - could point Coldarr at a server of its own and collect them.
fn fill_secrets(
    app: &str,
    conn: &mut Connection,
    request: &Request,
    saved: &Connection,
) -> anyhow::Result<()> {
    let moved = !same_address(&conn.url, &saved.url);
    // qBittorrent alone can do without its key, so it has a box to drop the saved one.
    let optional_key = takes_api_key(app) && takes_password(app);
    let forget_key = optional_key && request.checked("clear_api_key");

    conn.api_key = request.trimmed("api_key");
    if forget_key {
        conn.api_key.clear();
    } else if conn.api_key.is_empty() && !saved.api_key.is_empty() {
        let or_forget = if optional_key {
            ", or tick Forget the saved API key"
        } else {
            ""
        };
        let key = key_name(app);
        ensure!(
            !moved,
            "Enter the {key} again for this URL{or_forget}: a saved {key} is only sent to the URL it was saved for."
        );
        conn.api_key.clone_from(&saved.api_key);
    }

    // Where there's a username to give, a password without one is no login at all, so an old
    // one mustn't linger.
    conn.password.clear();
    if takes_password(app) && (!takes_username(app) || !conn.username.is_empty()) {
        conn.password = request.field("password");
        if conn.password.is_empty() && !saved.password.is_empty() {
            ensure!(
                !moved,
                "Enter the password again for this URL: a saved password is only sent to the URL it was saved for."
            );
            conn.password.clone_from(&saved.password);
        }
    }
    Ok(())
}

/// Whether two URLs name the same place, allowing for case where URLs ignore it, a default
/// port written out, and a trailing slash. It errs toward "no": a URL that doesn't parse
/// matches only itself.
pub fn same_address(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a == b {
        return true;
    }
    let (Ok(a), Ok(b)) = (Url::parse(a), Url::parse(b)) else {
        return false;
    };
    let place = |url: &Url| {
        let path = url.path().trim_end_matches('/').to_string();
        let query = url.query().map(str::to_string);
        let host = url.host_str().map(str::to_string);
        (
            url.scheme().to_string(),
            host,
            url.port_or_known_default(),
            path,
            query,
        )
    };
    place(&a) == place(&b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_compared_as_urls() {
        for (a, b, same) in [
            ("http://radarr:7878", "http://radarr:7878/", true),
            (" http://radarr:7878 ", "HTTP://RADARR:7878", true),
            ("https://radarr", "https://radarr:443/", true),
            ("http://radarr/base/", "http://radarr/base", true),
            ("not a url", "not a url", true),
            ("not a url", "nor this", false),
            ("http://radarr", "https://radarr", false),
            ("http://radarr", "http://radarr:7878", false),
            ("http://radarr/a", "http://radarr/b", false),
            ("http://radarr/a", "http://radarr/A", false),
            ("http://radarr/?a", "http://radarr/", false),
            ("http://radarr", "http://radarr.evil.example", false),
            ("http://radarr", "", false),
        ] {
            assert_eq!(same_address(a, b), same, "{a:?} and {b:?}");
            assert_eq!(same_address(b, a), same, "{b:?} and {a:?}");
        }
    }
}
