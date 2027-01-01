use std::sync::Arc;

use url::Url;

use super::Server;
use crate::config::MediaServer;
use crate::http::escape_segment;
use crate::linkcache;
use crate::model::ArrApp;
use crate::paths;
use crate::secrets::Source;

/// A link from Plan or History to an item in one of the apps, shown as the app's icon.
pub(super) struct Link {
    pub app: &'static str,
    pub url: String,
}

/// What it takes to link to any item: where each app is for a browser, and what the link
/// cache (see [`linkcache`]) last saw. Nothing here asks an app anything, so it costs
/// nothing per page view.
pub(super) struct Links {
    radarr: Option<String>,
    sonarr: Option<String>,
    media: Option<String>,
    media_server: MediaServer,
    pub cache: Arc<linkcache::Snapshot>,
}

impl Links {
    /// Links for one item: to the app that manages it, by its title slug, and to the
    /// media server, if it's known to have an item at `path`. Whatever isn't known is left out.
    pub fn of(&self, app: ArrApp, title_slug: &str, path: &str) -> Vec<Link> {
        let mut links = Vec::new();
        let (base, section) = match app {
            ArrApp::Radarr => (&self.radarr, "movie"),
            ArrApp::Sonarr => (&self.sonarr, "series"),
        };
        if let Some(base) = base
            && !title_slug.is_empty()
        {
            let url = format!("{base}/{section}/{}", escape_segment(title_slug));
            links.push(Link {
                app: app.as_str(),
                url,
            });
        }
        // IDs cached from one media server mean nothing to another.
        if let Some(base) = &self.media
            && self.cache.media_server == self.media_server
            && let Some(id) = self.cache.media_id_by_path.get(&paths::clean(path))
        {
            let server = escape_segment(&self.cache.media_server_id);
            let url = match self.media_server {
                MediaServer::Jellyfin if server.is_empty() => {
                    format!("{base}/web/index.html#/details?id={}", escape_segment(id))
                }
                MediaServer::Jellyfin => format!(
                    "{base}/web/index.html#/details?id={}&serverId={server}",
                    escape_segment(id)
                ),
                MediaServer::Plex => format!(
                    "{base}/web/index.html#!/server/{server}/details?key={}",
                    escape_segment(&format!("/library/metadata/{id}"))
                ),
            };
            links.push(Link {
                app: self.media_server.app(),
                url,
            });
        }
        links
    }
}

impl Server {
    pub(super) fn links(&self) -> Links {
        // The external URL, or else the one Coldarr itself uses. Only a web address makes a
        // link: a browser would run a "javascript:" one.
        let base = |app: &str| {
            let (conn, source) = self.connections.effective(app);
            let set = source != Source::None && conn.enabled;
            let url = if conn.external_url.is_empty() {
                conn.url
            } else {
                conn.external_url
            };
            let web = Url::parse(&url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
            (set && web).then(|| url.trim_end_matches('/').to_string())
        };
        let media_server = self.config().media_server;
        Links {
            radarr: base("radarr"),
            sonarr: base("sonarr"),
            media: base(media_server.app()),
            media_server,
            cache: self.link_cache.get(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_server_links_name_the_server() {
        let (jellyfin, plex) = (MediaServer::Jellyfin, MediaServer::Plex);
        for (cached, used, server, want) in [
            (
                jellyfin,
                jellyfin,
                "",
                Some("http://tv/web/index.html#/details?id=a%2F1"),
            ),
            (
                jellyfin,
                jellyfin,
                "srv",
                Some("http://tv/web/index.html#/details?id=a%2F1&serverId=srv"),
            ),
            (
                plex,
                plex,
                "srv",
                Some(
                    "http://tv/web/index.html#!/server/srv/details?key=%2Flibrary%2Fmetadata%2Fa%2F1",
                ),
            ),
            // Since another server was picked, its IDs haven't been looked up.
            (jellyfin, plex, "srv", None),
        ] {
            let links = Links {
                radarr: None,
                sonarr: None,
                media: Some("http://tv".into()),
                media_server: used,
                cache: Arc::new(linkcache::Snapshot {
                    media_server: cached,
                    media_id_by_path: [("/cold/A".to_string(), "a/1".to_string())].into(),
                    media_server_id: server.into(),
                    ..linkcache::Snapshot::default()
                }),
            };
            let found = links.of(ArrApp::Radarr, "a", "/cold/A/");
            let found = found.first().map(|link| (link.app, link.url.as_str()));
            assert_eq!(found, want.map(|url| (used.app(), url)));
        }
    }
}
