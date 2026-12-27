use std::sync::Arc;

use url::Url;

use super::Server;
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
    jellyfin: Option<String>,
    pub cache: Arc<linkcache::Snapshot>,
}

impl Links {
    /// Links for one item: to the app that manages it, by its title slug, and to Jellyfin,
    /// if it's known to have an item at `path`. Whatever isn't known is left out.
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
        if let Some(base) = &self.jellyfin
            && let Some(id) = self.cache.jellyfin_path_to_id.get(&paths::clean(path))
        {
            let mut url = format!("{base}/web/index.html#/details?id={}", escape_segment(id));
            let server = &self.cache.jellyfin_server_id;
            if !server.is_empty() {
                url.push_str("&serverId=");
                url.push_str(&escape_segment(server));
            }
            links.push(Link {
                app: "jellyfin",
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
        Links {
            radarr: base("radarr"),
            sonarr: base("sonarr"),
            jellyfin: base("jellyfin"),
            cache: self.link_cache.get(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jellyfins_links_name_its_server_if_its_known() {
        for (server, want) in [
            ("", "http://jf/web/index.html#/details?id=a%2F1"),
            (
                "srv",
                "http://jf/web/index.html#/details?id=a%2F1&serverId=srv",
            ),
        ] {
            let links = Links {
                radarr: None,
                sonarr: None,
                jellyfin: Some("http://jf".into()),
                cache: Arc::new(linkcache::Snapshot {
                    jellyfin_path_to_id: [("/cold/A".to_string(), "a/1".to_string())].into(),
                    jellyfin_server_id: server.into(),
                    ..linkcache::Snapshot::default()
                }),
            };
            let found = links.of(ArrApp::Radarr, "a", "/cold/A/");
            assert_eq!(found.len(), 1);
            assert_eq!((found[0].app, found[0].url.as_str()), ("jellyfin", want));
        }
    }
}
