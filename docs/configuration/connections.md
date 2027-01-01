# Connections

Connection info for Radarr, Sonarr, Lidarr, your media server, and your download
client (a URL plus an API key, token or login) is **not** part of `coldarr.yaml`. It's
stored encrypted at rest, alongside the config file, in
`connections.enc.json` (with a random key auto-generated on first run at
`.coldarr.key` next to it). You can set/inspect it three ways, in order of
precedence:

1. **Environment variables** - `RADARR_URL` / `RADARR_API_KEY` (and
   `SONARR_*`, `LIDARR_*`, `JELLYFIN_*`, plus `JELLYFIN_ENABLED`), `PLEX_URL` /
   `PLEX_TOKEN`, and the
   [download client's](#download-clients). If set, these always win, regardless of what's stored - useful for infra-as-code
   deployments that don't want to touch the GUI at all.
2. **The web GUI's Connections page** (**Settings > Connections**) - fill in
   URL + API key, hit "Test connection" to confirm it actually works, then
   Save. If an app's env vars are set, its fields show locked with a note
   explaining why. Left blank, a saved API key or password stays as it is,
   but only for the URL it was saved for: after changing the URL, type it
   again (for qBittorrent's optional key, you can tick **Forget the saved
   API key** instead). That way nobody at a signed-in browser can send your
   saved secrets to a server of their own just by changing the URL. The
   same goes for the OIDC client secret under **Settings > Auth** and its
   issuer URL.
3. **The CLI**: `coldarr connections set/list/test/delete` - see the
   [CLI guide](../usage/cli.md#setting-up-connections).

Radarr and Sonarr are what Coldarr tiers. The rest are optional:

- **Jellyfin or Plex** keeps Favorites on hot storage and refreshes moved items -
  see [Media servers](#media-servers).
- **qBittorrent, Deluge or Transmission** turns on download tiering: finished
  downloads move from the download drive to seed storage once they've
  settled, and can be removed once their trackers' seeding requirements are
  met - see [Downloads and seeding](downloads.md).
- **Lidarr** is only used for download tiering. Coldarr doesn't move music
  libraries; it asks Lidarr whether a music download has been imported before
  moving that download.

*Threat model:* this protects against the connection file leaking through
casual exposure (pasted into a support thread, an accidentally-committed
volume backup) - not against an attacker who already has read access to
the container/filesystem, since the key lives right next to the
ciphertext on the same volume.

## Media servers

Coldarr works with one media server at a time: the one picked under **Media
server** on the Connections page, or as `media_server` in `coldarr.yaml`. It's
Jellyfin unless you change it.

| Server | URL | Signs in with | Environment variables |
| --- | --- | --- | --- |
| [Jellyfin](jellyfin.md) | `http://jellyfin:8096` | An API key | `JELLYFIN_URL`, `JELLYFIN_API_KEY` |
| [Plex](plex.md) | `http://plex:32400` | The server owner's token | `PLEX_URL`, `PLEX_TOKEN` |

If you leave the other one connected, its movies and shows still don't count as
orphaned storage.

## Download clients

Coldarr works with the downloads of one client at a time: the one picked
under **Download client** on the Connections page, or as `torrents.client` in
`coldarr.yaml`. It's qBittorrent unless you change it.

| Client | URL | Signs in with | Environment variables |
| --- | --- | --- | --- |
| qBittorrent | Its WebUI, such as `http://qbittorrent:8080` | An API key (qBittorrent 5.2+), a WebUI username and password, or neither, if its WebUI skips authentication for Coldarr's address | `QBITTORRENT_URL`, `QBITTORRENT_API_KEY`, `QBITTORRENT_USERNAME`, `QBITTORRENT_PASSWORD` |
| Deluge | Its Web UI, such as `http://deluge:8112` - not the daemon's port, 58846 | The Web UI's password | `DELUGE_URL`, `DELUGE_PASSWORD` |
| Transmission | `http://transmission:9091` | A username and password, or neither, if it doesn't ask for them | `TRANSMISSION_URL`, `TRANSMISSION_USERNAME`, `TRANSMISSION_PASSWORD` |

Deluge has to be version 2 or later with its **Label** plugin turned on, and
Transmission 3.00 or later. **Test connection** checks for both. If the
Deluge Web UI isn't connected to its daemon, Coldarr connects it. If
Transmission only accepts certain addresses or host names (its RPC
whitelists), add Coldarr's address and the host name in its URL.

## External URLs

Radarr, Sonarr, Jellyfin, and Plex each also take an optional external URL.
It's used only to build the clickable links in the Plan and History pages'
Links column - e.g. a public hostname your reverse proxy exposes instead of
the connection URL. Left blank, links fall back to the connection URL. The
external URL doesn't need to be reachable from Coldarr itself, only from
your browser.
