//! Tests a Radarr/Sonarr/Lidarr/Jellyfin/qBittorrent connection against the app's
//! own API - shared by the CLI's `connections test` command and the web GUI's "Test
//! connection" button so both exercise the exact same check.

use anyhow::bail;

use crate::arrapi::{LidarrClient, RadarrClient, SonarrClient};
use crate::secrets::Connection;
use crate::{jellyfin, qbit};

/// The connections Coldarr knows how to test.
pub const APPS: [&str; 5] = ["radarr", "sonarr", "lidarr", "jellyfin", "qbittorrent"];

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
        "qbittorrent" => qbit_client(conn).version(),
        "jellyfin" => {
            let (version, _) = jellyfin::Client::new(&conn.url, &conn.api_key).ping()?;
            Ok(version)
        }
        _ => bail!("unknown app {app:?}"),
    }
}

/// Builds a qBittorrent client from a stored or effective connection - the one
/// place a connection's fields are mapped onto qBittorrent's three ways of signing
/// in.
pub fn qbit_client(conn: &Connection) -> qbit::Client {
    qbit::Client::new(
        &conn.url,
        qbit::Auth {
            api_key: conn.api_key.clone(),
            username: conn.username.clone(),
            password: conn.password.clone(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::{Reply, Request, Server};

    fn answer(r: &Request) -> Reply {
        match r.path.as_str() {
            "/api/v2/auth/login" if r.form("password") == "secret" => {
                Reply::ok("Ok.").with_header("Set-Cookie", "SID=s; Path=/; HttpOnly")
            }
            "/api/v2/auth/login" => Reply::ok("Fails."),
            "/api/v2/app/version" => Reply::ok("1.2.3"),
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
                username: "admin".into(),
                password: "secret".into(),
                ..conn
            };
            test("qbittorrent", &conn).unwrap();
            assert_eq!(server.requests().last().unwrap().header("cookie"), "SID=s");
            conn.password = "nope".into();
            assert!(test("qbittorrent", &conn).is_err());
        }
    }

    #[test]
    fn unknown_and_unreachable_apps_fail() {
        assert!(!valid("plex"));
        assert!(test("plex", &Connection::default()).is_err());
        let conn = Connection {
            url: Server::unreachable(),
            ..Connection::default()
        };
        for app in APPS {
            assert!(test(app, &conn).is_err(), "{app}");
        }
    }
}
