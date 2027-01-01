<h1>
  <img src="./docs/assets/icon-512.png" alt="Coldarr logo" width="32" />
  Coldarr
</h1>

[![Since](https://img.shields.io/badge/since-07%2F05%2F2026-2563EB?style=flat-square&logo=github&logoColor=white)](https://github.com/voc0der/Coldarr)
[![License](https://img.shields.io/github/license/voc0der/Coldarr?label=&style=flat-square&logo=opensourceinitiative)](LICENSE.md)
[![Release](https://img.shields.io/github/v/release/voc0der/Coldarr?label=&style=flat-square&logo=github)](https://github.com/voc0der/Coldarr/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/voc0der/Coldarr/ci.yml?branch=main&label=CI&style=flat-square&logo=githubactions)](https://github.com/voc0der/Coldarr/actions/workflows/ci.yml)
[![Coverage](https://img.shields.io/badge/coverage-100.0%25-brightgreen?style=flat-square&logo=rust)](https://voc0der.github.io/Coldarr/development/contributing/#coverage)
[![Issues](https://img.shields.io/github/issues/voc0der/Coldarr?style=flat-square&logo=github)](https://github.com/voc0der/Coldarr/issues)
[![Docker Pulls](https://img.shields.io/docker/pulls/voc0der/coldarr?label=pulls&style=flat-square&logo=docker)](https://hub.docker.com/r/voc0der/coldarr)
[![Image Size](https://img.shields.io/docker/image-size/voc0der/coldarr?sort=date&label=size&style=flat-square&logo=docker)](https://hub.docker.com/r/voc0der/coldarr)

Move older movies and shows off your main storage and onto overflow drives. Tell Coldarr which drives are which, and it works out what's safe to move and has Radarr and Sonarr do the moving, so their libraries always match what's on disk. New additions, active downloads, and Jellyfin or Plex favorites stay on your main storage. With qBittorrent, Deluge or Transmission, it can also move finished downloads to a seed drive and clear them out once your trackers are satisfied. Preview each plan first, or put it on a schedule. See the [full feature list](https://voc0der.github.io/Coldarr/features/).

**[Documentation](https://voc0der.github.io/Coldarr/)** · [Quick start](https://voc0der.github.io/Coldarr/getting-started/) · [Configuration](https://voc0der.github.io/Coldarr/configuration/)

<hr>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="./docs/assets/screenshots/dashboard-dark.png">
  <img src="./docs/assets/screenshots/dashboard-light.png" width="1000" alt="Coldarr dashboard: library counts, connection status, and each drive's usage against its target">
</picture>
<br>
<sub>More screenshots in the <a href="https://voc0der.github.io/Coldarr/screenshots/">gallery</a>.</sub>

## Setup

### Docker

1. Download the [example compose file](https://github.com/voc0der/Coldarr/blob/main/docker-compose.example.yml):

```bash
curl -L https://raw.githubusercontent.com/voc0der/Coldarr/main/docker-compose.example.yml -o docker-compose.yml
```

2. Set your media paths in it, then start it:

```bash
docker compose up -d
```

3. Open `http://localhost:8478` and sign in with the password from `docker compose logs coldarr`.

The [quick start](https://voc0der.github.io/Coldarr/getting-started/) walks through connecting Radarr, Sonarr, and Jellyfin or Plex, adding your drives, and your first plan. Docker environment variables: [reference](https://voc0der.github.io/Coldarr/configuration/docker/#environment-variables).

> [!NOTE]
> The optional [Restore User Data After Move](https://github.com/voc0der/jellyfin-plugin-restore-userdata-after-move) Jellyfin plugin puts back the watch history a move leaves behind.

#### Build manually
See [Building from source](https://voc0der.github.io/Coldarr/usage/cli/#building-from-source).

## Contributing

Review the [contributing guide](https://voc0der.github.io/Coldarr/development/contributing/) for contributor guidelines; pull requests and issues for bugs or feature requests are welcome.

## License

[GPL-3.0](LICENSE.md). Radarr, Sonarr, Lidarr, Jellyfin, Plex, qBittorrent, Deluge, and Transmission logos in the web interface come from [selfh.st/icons](https://github.com/selfhst/icons), licensed [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
