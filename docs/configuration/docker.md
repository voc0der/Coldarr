# Docker and environment

See the [quick start](../getting-started.md) for the compose one-liner. The
default command is `serve` - a persistent GUI, not a one-shot job.
Everything Coldarr persists (`coldarr.yaml`, the encrypted connection
store + its key, move history) lives under one bind-mounted `/config`
directory. To run one-shot CLI commands (or a cron job) against that same
volume instead of the GUI, see the
[CLI guide](../usage/cli.md#running-the-cli-in-docker).

## Environment variables

The image understands these variables directly. **Everything else** (tiers,
tags, thresholds) goes through `coldarr.yaml`, which supports `${VAR}`
substitution against whatever environment variables you pass to the
container.

### Container

`PUID` / `PGID`
:   The uid/gid the process runs as, so it can read your bind mounts. Same
    convention as Radarr/Sonarr/Jellyfin images. Default `1000`/`1000`.
    Ignored if the container is already started as non-root
    (`docker run --user`, compose `user:`, a rootless runtime, or a
    Kubernetes securityContext) - the entrypoint skips straight to running
    as whatever user it was given.

`TZ`
:   Container timezone, mostly cosmetic for log timestamps.

`COLDARR_CONFIG`
:   Path to the config file. Default `/config/coldarr.yaml` (via the image's
    `/config` working directory).

### Web server

`COLDARR_LISTEN_ADDR`
:   Address `serve` listens on, in `host:port` form - a bare port number
    is normalized to `:port` (all interfaces), but anything else must include
    the colon yourself, e.g. `0.0.0.0:8555` or `127.0.0.1:8555`. Default
    `:8478`.

`COLDARR_TLS_CERT_FILE` / `COLDARR_TLS_KEY_FILE`
:   Certificate and private-key paths. Set both to make `coldarr serve`
    listen with HTTPS directly.

`COLDARR_TRUSTED_REVERSE_PROXIES_CIDR` (`TRUSTED_REVERSE_PROXIES_CIDR`)
:   Comma-separated proxy CIDRs whose `Forwarded` / `X-Forwarded-Proto` /
    `X-Forwarded-Host` / `X-Forwarded-For` headers should be trusted. Headers
    from other remote IPs are ignored. Coldarr refuses form submissions from
    other sites, which over plain HTTP it checks by comparing the page's
    address with the `Host` header. A plain-HTTP proxy that rewrites `Host`
    therefore needs to be listed here and send `X-Forwarded-Host`, or saving
    settings fails with a 403. `X-Forwarded-For` gives each browser's own
    address, which the [sign-in limit](#sign-in) counts attempts against:
    behind a proxy that isn't listed, every browser counts as the proxy, so
    one that keeps getting the password wrong holds up everyone's password
    sign-ins. List only the proxies' own addresses: anything sending from a
    listed address can say what it likes in these headers.

### Sign-in

`COLDARR_PASSWORD`
:   Password that gates the GUI whenever OIDC is disabled. If unset (and
    `COLDARR_PASSWORD_FILE` isn't either), a random 64-character password is
    generated on every start and printed to the container's console log,
    with a warning that it won't survive a restart - set this to keep it
    stable. Irrelevant once OIDC is enabled. After 10 wrong passwords in 15
    minutes, a browser's address (for IPv6, its /64) has to wait until the
    oldest of them is 15 minutes old, even to try the right one. Signing in
    clears its count. The log records each wrong password and sign-in, with
    the address it came from.

`COLDARR_PASSWORD_FILE`
:   Path to a file containing the password (its contents win over
    `COLDARR_PASSWORD` if both are set) - point this at a Docker secret or
    any file you bind-mount into the container.

`COLDARR_AUTH_PROXY_HEADER`
:   Lets a reverse proxy that already signs users in do so for Coldarr too. Set it
    to the header the proxy names the user in, such as `Remote-User`. Off unless
    set - see [Signing in through a reverse proxy](#signing-in-through-a-reverse-proxy).

`COLDARR_OIDC_ENABLED` / `COLDARR_OIDC_ISSUER_URL` / `COLDARR_OIDC_CLIENT_ID` / `COLDARR_OIDC_CLIENT_SECRET`
:   OIDC auth overrides. When any are set, env values win over GUI-saved
    values. Set `COLDARR_OIDC_ENABLED=false` to disable OIDC entirely for
    troubleshooting.

`COLDARR_OIDC_REDIRECT_URL` / `COLDARR_OIDC_REQUIRED_GROUP` / `COLDARR_OIDC_GROUPS_CLAIM`
:   Optional OIDC details. Required group defaults to `coldarr`; groups claim
    defaults to `groups`. Set the redirect URL to Coldarr's public address
    followed by `/auth/callback`, such as
    `https://coldarr.example.com/auth/callback`. Without it, each sign-in
    builds that address from the request's `Host` header, which the
    container's log warns about at startup. A sign-in only finishes in the
    browser it started in, so start it at the redirect URL's address.

`COLDARR_OIDC_AUTO_LOGIN`
:   Set to `true`/`false` to skip straight to the IdP instead of showing a
    login button, overriding the GUI-saved **Settings > Auth** checkbox. The
    login page shown right after signing out stays manual, so logging out
    doesn't sign you straight back in.

`COLDARR_OIDC_CLIENT_SECRET_POST`
:   Set to `true` for providers whose client registration uses
    `token_endpoint_auth_method: client_secret_post` (common with Authelia).
    The GUI exposes this as a checkbox under **Settings > Auth**.

#### Signing in through a reverse proxy

With Authelia, Authentik, oauth2-proxy or similar in front of Coldarr, whoever the
proxy has signed in can go straight in, without the password or OIDC:

```yaml
environment:
  COLDARR_AUTH_PROXY_HEADER: Remote-User
  COLDARR_TRUSTED_REVERSE_PROXIES_CIDR: 172.18.0.5/32   # the proxy's own address
```

| Proxy | Header |
| --- | --- |
| Authelia | `Remote-User` |
| Authentik | `X-authentik-username` |
| oauth2-proxy | `X-Forwarded-User` |

Everyone the proxy names gets full access: Coldarr has no roles, and doesn't check
the name or any groups. Use the proxy's rules to limit who can reach it. Requests
without the header still get Coldarr's own sign-in page.

!!! warning "Anyone who can send the header from a trusted address is signed in"

    - List only the proxy's own address in `COLDARR_TRUSTED_REVERSE_PROXIES_CIDR`,
      not its whole network: every other container there could sign itself in.
      Coldarr doesn't start if the list is empty or covers every address.
    - Don't publish Coldarr's port. Docker can make a connection to a published port
      look like it came from the Docker network's gateway.
    - Have the proxy replace or remove the header on every request it passes on,
      including for paths it lets through without signing in. Coldarr ignores the
      header when it's there twice.

If you still get the sign-in page, look for `auth: ignoring the remote-user header`
in the log: it gives the address the header came from, which isn't in the list.

### Connections

`RADARR_URL` / `RADARR_API_KEY` (`SONARR_*`, `LIDARR_*`, `JELLYFIN_*`, `JELLYFIN_ENABLED`)
:   Connection overrides - see [Connections](connections.md).

`PLEX_URL` / `PLEX_TOKEN`
:   Plex connection overrides: its address and the server owner's token - see
    [Plex](plex.md#setup).

`QBITTORRENT_URL` / `QBITTORRENT_API_KEY` / `QBITTORRENT_USERNAME` / `QBITTORRENT_PASSWORD`
:   qBittorrent connection overrides. The URL alone is enough when qBittorrent's
    WebUI skips authentication for Coldarr's address; otherwise set an API key
    (qBittorrent 5.2+) or a username and password.

`DELUGE_URL` / `DELUGE_PASSWORD`
:   Deluge connection overrides: its Web UI's address and password.

`TRANSMISSION_URL` / `TRANSMISSION_USERNAME` / `TRANSMISSION_PASSWORD`
:   Transmission connection overrides. The URL alone is enough when Transmission
    doesn't ask for a login.

These connect a media server or download client; which one Coldarr uses is set on
the Connections page, or as `media_server` and `torrents.client` in
`coldarr.yaml` - see [Media servers](connections.md#media-servers) and
[Download clients](connections.md#download-clients).

### Move timing

`COLDARR_SETTLE_CHECK_INTERVAL` / `COLDARR_SETTLE_STABLE_CHECKS` / `COLDARR_SETTLE_MAX_WAIT`
:   Tune how long `apply` waits for a move to actually land on disk before
    starting the next one queued for the same volume (durations such as
    `5s`, `1h30m` or `6h`). Defaults suit typical local disks; raise `MAX_WAIT` for
    very large files on slow/network storage.

`COLDARR_JELLYFIN_RESOLVE_TIMEOUT` / `COLDARR_JELLYFIN_RESOLVE_INTERVAL`
:   How long `apply` waits, after the moves finish, for Jellyfin to index
    each item at its new path so its artwork can be refreshed (durations;
    defaults `15m` / `10s`, the interval backing off to a minute
    between polls). Raise the timeout if you see
    `no Jellyfin item appeared at ... within` in the logs - see
    [Jellyfin](jellyfin.md#refresh-timeouts).

`COLDARR_PLEX_RESOLVE_TIMEOUT` / `COLDARR_PLEX_RESOLVE_INTERVAL`
:   The same for [Plex](plex.md#scanning-after-moves) (defaults `15m` / `5s`).

## Media paths

Tier paths must be bind-mounted at the *same path Radarr/Sonarr use
internally* - Coldarr compares its own disk checks and the root folder
paths the Arr APIs report as literal strings, so a mismatched mount looks
like a misplaced or unavailable path.

Downloads tiers follow the same rule with your download client: mount the
download drive and seed storage at the *same paths the client uses* (if it
saves to `/downloads` and seeds from `/seed`, so does Coldarr). Coldarr spots
a download folder mounted from the wrong drive - the client lists finished
downloads there that Coldarr can't see - and won't move anything to or from
it. Read-only mounts are fine, unless you mark a downloads tier as not
read-only to delete orphaned files in it: then that folder has to be mounted
read-write. See [Downloads and seeding](downloads.md).

## Example compose file

Download the
[`docker-compose.example.yml`](https://github.com/voc0der/Coldarr/blob/main/docker-compose.example.yml)
and edit the paths before starting Coldarr. The repository also includes an
[`.env.example`](https://github.com/voc0der/Coldarr/blob/main/.env.example)
for optional environment overrides.

??? example "Complete compose example"

    ```yaml title="docker-compose.example.yml"
    --8<-- "docker-compose.example.yml"
    ```
