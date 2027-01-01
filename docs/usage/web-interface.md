# Web interface

`coldarr serve` runs the web GUI, and is the Docker image's default command.
It listens on port `8478` by default; override that with `--listen` or
`COLDARR_LISTEN_ADDR`.

## Signing in

The web GUI can view connection status and trigger real moves, so it's never
reachable unauthenticated: without OIDC configured, it falls back to a single
shared password instead - see [Docker](../configuration/docker.md#sign-in)
for how that password is set (`COLDARR_PASSWORD`/`COLDARR_PASSWORD_FILE`), or
configure real identity-provider-backed login and group-based access via
**Settings > Auth** (or `COLDARR_OIDC_*` env vars). Behind a reverse proxy that
already signs users in, such as Authelia, Coldarr can
[go by that instead](../configuration/docker.md#signing-in-through-a-reverse-proxy).

## Pages

Once signed in:

- **Dashboard** - tier usage/space allotment, library item counts by
  decision (protected/hot/cold), downloads by state, connection status.
  **Storage tiers** switches between two views, and your browser remembers
  the one you pick:
    - **Chart** - a bar for each disk, with a mark at a cold tier's target and
      hatching past its max. Paths of one tier that share a disk share a bar.
      This is the view it opens with once you have both a hot and a cold tier.
    - **Table** - a row for each path, with exact sizes and limits.
- **Plan** - the same dry-run preview as the CLI's `plan`, with an Apply
  button (confirm dialog, then executes through Radarr/Sonarr) and live
  progress of the current (or most recent) apply run, auto-refreshing
  until it finishes.
- **Downloads** (with a download client connected) - the same dry run and Apply
  for downloads: what moves to seed storage next, what's held back and why,
  what's done seeding, and recent moves and removals. See
  [Downloads and seeding](../configuration/downloads.md).
- **History** - every move Coldarr has executed, with a size-verification
  check to catch a transfer a crash left half-done.
- **Settings**:
    - **Connections** - configure/test Radarr/Sonarr/Lidarr, and pick your media
      server (Jellyfin or Plex) and download client (qBittorrent, Deluge or
      Transmission).
    - **Storage tiers** - add/edit/delete hot and cold tiers, live per-path
      disk usage.
    - **Downloads** (with a download client connected) - settle time, label
      rules, seeding rules, and removal.
    - **Orphaned Storage** - folders on a tier path that Radarr, Sonarr,
      Lidarr, your media server, and your download client no longer track, including
      leftovers from an interrupted move, and whether each tier path is
      writable. With a client connected, a panel compares the download folders
      against it file by file, with a Delete button for tiers marked as not read-only.
    - **Auth** - optional OIDC login and group access.
    - **Notifications** - run summaries through Apprise, to Discord, or to a
      JSON webhook of your own.
    - **Scheduler** - optionally run the plan, a cold-storage health check,
      or background scans on a schedule - see
      [features](../features.md#keeping-tabs-on-it-without-watching-it) for
      details.

The info icon in the top right corner of every page shows which version of
Coldarr is running, with links to its source and documentation.

The [screenshot gallery](../screenshots.md) shows each of these pages.

Prefer the CLI, or scripting Coldarr instead of clicking through the GUI?
See the [CLI guide](cli.md) for the full command reference.
