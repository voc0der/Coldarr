# Plex

Plex is optional, and only ever a consumer of the library - it never moves
anything. It is used to read your Favorites collections (so what's in them is
kept on, or reclaimed to, hot storage), and is told where each title went
after a move.

Coldarr works with one media server at a time, and that's
[Jellyfin](jellyfin.md) unless you pick Plex.

## Setup

1. Under **Settings > Connections**, pick Plex under **Media server** and
   save. In `coldarr.yaml`, that's `media_server: plex`.
2. Enter Plex's URL, such as `http://plex:32400`, and a token. Plex explains
   [how to find yours](https://support.plex.tv/articles/204059436-finding-an-authentication-token-x-plex-token/).
   It has to belong to the account that owns the server: other accounts can't
   start scans.
3. Select **Test connection**, then save.

`PLEX_URL` and `PLEX_TOKEN` [set the connection](connections.md) from the
environment. If Plex requires secure connections (**Settings > Network**), use
an `https://` URL that its certificate is valid for.

The links in Plan and History lead to Plex once **Refresh Links Cache** has run
again under **Settings > Scheduler**.

## Library paths

**Every tier path must be inside a Plex library of movies or shows**, mounted
at the same path Coldarr and Radarr/Sonarr use. A title moved to a folder that
no library covers disappears from Plex, and the log says which one:

```text
none of Plex's movie or show libraries include /mnt/sat1/movies/...
```

Add the hot and cold folders to the **same** library (**Edit library > Add
folders**). Plex then recognizes a moved title as the one it already has, and
keeps its artwork, watch state, date added and collections. If they're in
separate libraries, a moved title counts as newly added and drops out of its
collections, including Favorites.

## Favorites

Plex has no favorites for movies and shows, so Coldarr uses a collection: put
titles in one named **Favorites**, and they're kept on hot storage. Each library
can have its own, and capitalization doesn't matter. A season or an episode in
one counts for its whole show.

See [Scoring and Favorites](scoring.md#favorites) for the protection rules.

## Scanning after moves

Coldarr has Plex scan each title's new folder as soon as its move lands, and
waits for the title to turn up there. If you see

```text
could not refresh N item(s) in Plex: ... no Plex item appeared at ... within 15m0s
```

Plex didn't find it in time, and Coldarr starts a scan of every library
instead. Raise `COLDARR_PLEX_RESOLVE_TIMEOUT` if Plex needs longer. An apply run
holds Coldarr's apply lock until this finishes, so the timeout is also the
longest a finished run can block the next one.
