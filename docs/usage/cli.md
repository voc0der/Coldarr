# CLI

Most people will run Coldarr as the Docker web GUI - see the
[quick start](../getting-started.md) for that. This is for running it as a
binary or scripting it (cron, systemd, `docker compose run`) instead.

## Building from source

```sh
cargo build --release
cp target/release/coldarr .
```

Rust 1.95+ and a C compiler. See the
[development guide](../development/index.md) for details.

## Setting up connections

```sh
./coldarr connections set radarr --url http://localhost:7878 --api-key <key>
./coldarr connections set sonarr --url http://localhost:8989 --api-key <key>
cp coldarr.example.yaml coldarr.yaml   # or add tiers via `coldarr serve`
```

Radarr/Sonarr API keys are under **Settings > General** in each app. Jellyfin
is optional and set up the same way, with `jellyfin` as the app name. For
[Plex](../configuration/plex.md) instead, use `plex` with `--token`, and add
`media_server: plex` to `coldarr.yaml`. Also optional is
Lidarr (`lidarr`), for [download tiering](../configuration/downloads.md),
along with your download client. qBittorrent takes an API key (qBittorrent
5.2+), a WebUI login, or just the URL if its WebUI skips authentication for
Coldarr's address. Deluge takes its Web UI's password, and Transmission a
login if it asks for one:

```sh
./coldarr connections set qbittorrent --url http://localhost:8080 --username admin --password <password>
./coldarr connections set deluge --url http://localhost:8112 --password <password>
./coldarr connections set transmission --url http://localhost:9091 --username admin --password <password>
```

Coldarr uses qBittorrent unless `torrents.client` in `coldarr.yaml` says
`deluge` or `transmission`.

See [Connections](../configuration/connections.md) for how connections are
stored and env-var overrides.

## Commands

```sh
coldarr report   # tier usage + scored inventory, read-only
coldarr plan     # builds and prints a move plan, makes no changes
coldarr apply    # builds a plan, prompts, then executes it
coldarr apply -y # skip the confirmation prompt (e.g. for cron/systemd)
coldarr connections list|set|test|delete <radarr|sonarr|lidarr|jellyfin|plex|qbittorrent|deluge|transmission>
coldarr serve    # run the web GUI, default port 8478
coldarr version  # print the Coldarr version
coldarr completion <bash|zsh|fish|elvish|powershell>  # print a shell's completion script
```

Download tiering has no commands of its own yet: it runs from the web
interface's Downloads page and the scheduler.

All commands take `--config path/to/coldarr.yaml` (or `-c`; default
`./coldarr.yaml`, overridable via the `COLDARR_CONFIG` env var).

`serve` also takes `--listen`, `--tls-cert-file`, `--tls-key-file`,
`--trusted-reverse-proxies-cidr`, and `--auth-proxy-header`, each defaulting to its
[environment variable](../configuration/docker.md#web-server).

## Running the CLI in Docker

The image's default command is `serve`; override it to run one-shot CLI
commands against the same `/config` volume instead:

```sh
docker compose run --rm coldarr report
docker compose run --rm coldarr plan
docker compose run --rm coldarr apply --yes
```

```sh
# /etc/cron.d/coldarr - rebalance every night at 4am
0 4 * * * root docker compose -f /path/to/docker-compose.yml run --rm coldarr apply --yes
```
