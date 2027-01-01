//! Tests a connection to an app - Radarr, Sonarr, Lidarr, a media server or a download client -
//! against its own API. Shared by the CLI's `connections test` command and the web GUI's "Test
//! connection" button so both exercise the exact same check.

use std::sync::Arc;

use anyhow::bail;

use crate::arrapi::{LidarrClient, RadarrClient, SonarrClient};
use crate::downloader::Downloader;
use crate::medialibrary::{MediaLibrary, Patience};
use crate::secrets::Connection;
use crate::{deluge, env, jellyfin, plex, qbit, transmission};

/// The connections Coldarr knows how to test.
pub const APPS: [&str; 8] = [
    "radarr",
    "sonarr",
    "lidarr",
    "jellyfin",
    "plex",
    "qbittorrent",
    "deluge",
    "transmission",
];

pub fn valid(app: &str) -> bool {
    APPS.contains(&app)
}

/// Attempts to connect using `conn`'s URL and credentials and returns whatever
/// version the app reports. It never touches stored config - the caller decides
/// whether `conn` came from a form, the encrypted store, or an env var.
pub fn test(app: &str, conn: &Connection) -> anyhow::Result<String> {
    match app {
        "radarr" => RadarrClient::new(&conn.url, &conn.api_key).ping(),
        "sonarr" => SonarrClient::new(&conn.url, &conn.api_key).ping(),
        "lidarr" => LidarrClient::new(&conn.url, &conn.api_key).ping(),
        _ => match (media_library(app, conn), downloader(app, conn)) {
            (Some(server), _) => server.version(),
            (_, Some(client)) => client.version(),
            _ => bail!("unknown app {app:?}"),
        },
    }
}

/// Builds the client for a media server's stored or effective connection. `None` for an app
/// that isn't one.
///
/// How long a server takes to list a moved item depends on its own settings and the size of
/// the library, neither of which Coldarr can see - so how long to wait for it can be set
/// with `COLDARR_<APP>_RESOLVE_INTERVAL` and `COLDARR_<APP>_RESOLVE_TIMEOUT`.
pub fn media_library(app: &str, conn: &Connection) -> Option<Arc<dyn MediaLibrary>> {
    let patient = |mut patience: Patience| {
        let prefix = format!("COLDARR_{}_RESOLVE", app.to_uppercase());
        env::override_duration(&mut patience.interval, &format!("{prefix}_INTERVAL"));
        env::override_duration(&mut patience.timeout, &format!("{prefix}_TIMEOUT"));
        patience
    };
    Some(match app {
        "jellyfin" => {
            let mut client = jellyfin::Client::new(&conn.url, &conn.api_key);
            client.patience = patient(client.patience);
            Arc::new(client)
        }
        "plex" => {
            let mut client = plex::Client::new(&conn.url, &conn.api_key);
            client.patience = patient(client.patience);
            Arc::new(client)
        }
        _ => return None,
    })
}

/// Builds the client for a download client's stored or effective connection - the one place
/// a connection's fields are mapped onto each one's way of signing in. `None` for an app
/// that isn't one.
pub fn downloader(app: &str, conn: &Connection) -> Option<Arc<dyn Downloader>> {
    let Connection {
        url,
        api_key,
        username,
        password,
        ..
    } = conn;
    Some(match app {
        "qbittorrent" => Arc::new(qbit::Client::new(
            url,
            qbit::Auth {
                api_key: api_key.clone(),
                username: username.clone(),
                password: password.clone(),
            },
        )),
        "deluge" => Arc::new(deluge::Client::new(url, password)),
        "transmission" => Arc::new(transmission::Client::new(url, username, password)),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testserver::{Reply, Request, Server};

    fn answer(r: &Request) -> Reply {
        match r.path.as_str() {
            "/api/v2/auth/login" if r.form("password") == "secret" => {
                Reply::ok("Ok.").with_header("Set-Cookie", "SID=s; Path=/; HttpOnly")
            }
            "/api/v2/auth/login" => Reply::ok("Fails."),
            "/api/v2/app/version" => Reply::ok("1.2.3"),
            "/json" => match r.json()["method"].as_str().unwrap() {
                "auth.login" => {
                    Reply::json(&json!({ "result": r.json()["params"][0] == "secret" }))
                }
                "web.connected" => Reply::json(&json!({ "result": true })),
                "label.get_labels" => Reply::json(&json!({ "result": [] })),
                _ => Reply::json(&json!({ "result": "1.2.3" })),
            },
            "/transmission/rpc" if r.header("authorization") == "Basic YWRtaW46bm9wZQ==" => {
                Reply::status(401, "")
            }
            "/transmission/rpc" => Reply::json(&json!({
                "result": "success", "arguments": { "version": "1.2.3 (0)", "rpc-version": 17 },
            })),
            "/" => {
                Reply::ok(r#"{"MediaContainer": {"version": "1.2.3", "machineIdentifier": "id"}}"#)
            }
            _ => Reply::ok(r#"{"version": "1.2.3", "Version": "1.2.3"}"#),
        }
    }

    /// Local servers usually have a certificate nobody signed.
    #[test]
    fn every_app_over_http_and_local_https() {
        for server in [Server::new(answer), Server::tls(answer)] {
            let mut conn = Connection {
                url: server.url.clone(),
                api_key: "key".into(),
                username: "admin".into(),
                password: "secret".into(),
                ..Connection::default()
            };
            for app in APPS {
                assert!(valid(app));
                assert_eq!(test(app, &conn).unwrap(), "1.2.3", "{app}");
            }
            // The test signs in with the stored login, the way every later request
            // will.
            conn = Connection {
                api_key: String::new(),
                ..conn
            };
            test("qbittorrent", &conn).unwrap();
            assert_eq!(server.requests().last().unwrap().header("cookie"), "SID=s");
            conn.password = "nope".into();
            for app in ["qbittorrent", "deluge", "transmission"] {
                assert!(test(app, &conn).is_err(), "{app}");
            }
        }
    }

    #[test]
    fn unknown_and_unreachable_apps_fail() {
        assert!(!valid("emby"));
        assert!(test("emby", &Connection::default()).is_err());
        let conn = Connection {
            url: Server::unreachable(),
            ..Connection::default()
        };
        for app in APPS {
            assert!(test(app, &conn).is_err(), "{app}");
        }
    }
}
