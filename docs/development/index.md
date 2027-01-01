# Development

Notes for working on Coldarr itself - building, testing, and shipping a
release. If you just want to run Coldarr, see the [quick start](../getting-started.md).

## Building

```sh
cargo build --release   # target/release/coldarr
```

Rust 1.95+ and a C compiler, which builds the cryptography library
([aws-lc-rs](https://github.com/aws/aws-lc-rs)). The web GUI's templates, CSS,
htmx and icons are all built into the binary, and the release Docker image is a
multi-stage build that cross-compiles for each architecture (see `Dockerfile`).

The source is one crate. `src/main.rs` only calls `src/cli/`, and each other
module under `src/` starts with a comment saying what it's for: `engine` ties the
rest together for the CLI, `webui` and `scheduler` alike, `scoring` and `planner`
decide what should move, `mover` carries it out, and `arrapi` talks to Radarr, Sonarr
and Lidarr. What Coldarr needs from a media server is the trait in `medialibrary`, which
`jellyfin` and `plex` implement. The one for download clients is in `downloader`, which
`qbit`, `deluge` and `transmission` implement. The web GUI's pages are in `templates/`,
and the files it serves as they are in `static/`.

## Testing

For Rust changes, all of these should be clean before opening a PR. CI runs
these checks as well:

```sh
cargo fmt --check
cargo clippy --all-targets -- --deny warnings
scripts/coverage.sh --check   # the whole test suite, at 100% coverage
```

`cargo test` runs the tests alone. Line coverage must be 100%: the coverage script
fails, in CI too, while any line is uncovered. It needs one extra tool; see
[Contributing](contributing.md#coverage).

Every module has tests, including `src/cli/` (run through its real command line, and
in `tests/` as a separate process) and the `src/webui/` handlers (called directly,
against fake servers for Radarr, Sonarr, Lidarr and each media server and download client, and
a fake OIDC provider). What tests can't tell you is how a page looks - the web GUI is a set of
[Askama](https://askama.rs) templates with no JS framework, so verifying a UI change
still means actually running the server and looking at it:

1. Build a throwaway `coldarr.yaml` pointing tiers at temp directories, and
   (if the change needs library data) seed a `history.json` and/or stand up
   minimal fake Radarr/Sonarr HTTP servers - just enough of the Servarr v3
   API surface Coldarr actually calls (`GET /api/v3/movie`, `/tag`,
   `/qualityprofile`, `/queue`, `/movie/{id}`, `PUT /movie/editor`, and the
   `/series` equivalents) to exercise inventory/scoring/planning/apply
   end-to-end without touching a real Radarr/Sonarr instance.
2. Run `cargo run -- --config <path> serve --listen :<port>` in the
   background.
3. Drive it with a headless browser (Playwright works well - `chromium-cli`
   if available, otherwise the Python/Node `playwright` package directly)
   and take real screenshots, in both light and dark
   (`prefers-color-scheme`) - don't just grep the HTML. Check
   `console`/`pageerror` events too; a page can render its shell while a
   fetch silently fails.
4. For anything involving the background apply flow, override
   `COLDARR_SETTLE_CHECK_INTERVAL` / `COLDARR_SETTLE_STABLE_CHECKS` /
   `COLDARR_SETTLE_MAX_WAIT` (short durations, e.g. `1s`/`1`/`3s`) so a test
   run settles in seconds instead of waiting on real disk growth.

`tools/gallery/run.sh --serve` does steps 1, 2 and 4 for you - see below.

## Screenshots (gallery harness)

`tools/gallery/` runs Coldarr, built from your checkout, against a fake
world in one container: FUSE "drives" whose `statfs` reports whatever
capacity and usage `fixture.yaml` asks for (they keep only file names and sizes,
so a 16TB satellite at 89% costs nothing), and fake
Radarr/Sonarr/Jellyfin/qBittorrent serving the fixture's library and downloads.
Moves really copy between those drives over a few seconds, so apply, settle, and
landing confirmation all run for real. Each drive is its own mount, so
`require_mount`, shared-volume detection, and the dead-drive check behave as they
do in production. It's a separate Rust crate with its own `Cargo.lock`, and needs
Docker with FUSE on the host, plus Playwright for capturing.

```sh
tools/gallery/run.sh                      # every scene, light + dark, into docs/assets/screenshots/
tools/gallery/run.sh --only plan history  # just these scenes
tools/gallery/run.sh --only downloads downloads-settings downloads-applying downloads-activity
tools/gallery/run.sh --serve              # leave it running at http://127.0.0.1:18478 (password: gallery)
```

Scenes run in order, since some change state (`applying` really applies
the plan, `downloads-applying` moves downloads, and `dead-drive` unmounts a
satellite). The Downloads scenes cover cross-seeds, import checks, settling,
held downloads, tracker requirements, report-only removal, settings, and
recent activity after real moves. To change what the
screenshots show, edit `fixture.yaml` (drives, library, downloads, orphans, history)
and `tools/gallery/coldarr.yaml` (tiers, policy, schedules).

The fake qBittorrent supports the reads, moves, and seed relabels these
scenes use; it does not implement deletion. Its tracker hosts and download
names are fictional, and it never contacts a tracker. The capture checks
browser errors and the expected Downloads states as it goes. After changing the
gallery crate, run its own checks, as CI does, in `tools/gallery/`:

```sh
cargo fmt --check
cargo clippy --all-targets -- --deny warnings
cargo test
```

## Documentation

The site uses Zensical. See [Working on the documentation](documentation.md)
for installation, local previews, strict builds, and GitHub Pages setup.

## CI/CD

- `.github/workflows/ci.yml` - on every PR and push to `main`: formatting,
  Clippy, the tests with their coverage, the same checks of the gallery crate
  without coverage, and a Docker build (not pushed) that Grype scans for fixable
  high or critical vulnerabilities.
  This and the other workflows install the Rust release named by the Dockerfile's
  `rust` tag, so what's checked is what ships.
- The security workflows - Semgrep, CodeQL, Dependency Audit (`cargo-audit`
  and `pip-audit`), Gitleaks, zizmor, Fuzz, ZAP, and a scheduled
  Container Scan of both published architectures. See
  [Security checks](contributing.md#security-checks) for what each finds,
  when it runs, and how to run it locally.
- `.github/workflows/docs.yml` - builds the Zensical site in strict mode on
  documentation PRs and pushes to `main`, and deploys successful builds from
  `main` to GitHub Pages. See [publishing setup](documentation.md#publishing).
- `.github/workflows/renovate.yml` - runs Renovate (config in
  `.github/renovate.json5`) hourly, after every push to `main`, and when CI
  or another PR workflow finishes on a `renovate/*` branch. It keeps the
  crates (Coldarr's and the gallery's), GitHub Actions (pinned by commit), the
  Dockerfiles' base images, the scanners the workflows pin, and the documentation dependency up to date.
  Minor and patch updates share one PR, which merges on its own once CI passes and the release is 3 days
  old; majors wait for approval on the Dependency Dashboard issue. Security
  fixes skip the wait: Renovate opens them from the repo's Dependabot alerts
  and from osv.dev, and Dependabot's own security-update PRs are off so each
  fix arrives once. The alerts and GitHub's CodeQL default setup are
  configured separately under repo Settings > Security (no workflow file
  needed for those); the CodeQL workflow is a separate harness that fails
  PRs on findings.
- `.github/workflows/release.yml` - on publishing a GitHub Release: builds
  the amd64 and arm64 images and scans each with Grype, then pushes the
  multi-arch (amd64/arm64) image to both
  `ghcr.io/voc0der/coldarr` and `docker.io/voc0der/coldarr`, tagged with
  the release version, its `major.minor`, and `latest` (skipped for
  prereleases). Run by hand, it publishes a [nightly](#nightly-images) instead. GHCR
  authenticates with the repo's built-in `GITHUB_TOKEN` - no setup needed.
  Docker Hub needs two repo-level settings under Settings > Secrets and
  variables > Actions:

    - Variable `DOCKERHUB_USERNAME` - the Docker Hub username (`voc0der`)
    - Secret `DOCKERHUB_TOKEN` - a Docker Hub access token (Account
      Settings > Security > Personal access tokens on hub.docker.com; scope
      it to "Read & Write" on the `coldarr` repo, not a full account
      password)

## Contributing

See [Contributing](contributing.md) for branch/commit/PR naming. The
short version: one focused change per branch/PR - don't bundle unrelated
fixes/features together, even if they happened to be worked on in the same
sitting.

## Releasing

"Releasing" means more than merging to `main` - it means cutting an actual
versioned GitHub Release, because that's what `release.yml` listens for to
build and publish the Docker image. To ship a new version:

1. Make sure everything landing in the release is merged to `main` as
   separate, focused PRs (per Contributing above).
2. Decide the version bump: patch for pure fixes, minor for any new
   feature, following semver off the latest tag
   (`git tag --sort=-v:refname | head -1` or `gh release list --limit 1`).
3. Merge a `chore(release): prepare X.Y.Z` PR that sets `version` in `Cargo.toml`,
   and the same in `Cargo.lock`, which `cargo check` updates. Put the draft release
   notes in its description. The version Coldarr itself reports comes from the
   release's tag.
4. Cut the release:

    ```sh
    gh release create vX.Y.Z --title "vX.Y.Z - short summary" --notes "..."
    ```

    Title format: `vX.Y.Z - short summary`, joining multiple unrelated
    changes with " + " if a release bundles more than one (e.g.
    `v0.5.0 - safe concurrent apply + favicon`). Notes are hand-written
    markdown - `## Highlights` or `## Fix` sections, a bold lead-in per
    change, and *why* it matters, not just what changed. Look at past
    releases (`gh release view vX.Y.Z`) for the tone to match.

5. The image build/push happens automatically from there - no manual
   Docker steps. If its vulnerability scan fails, nothing is pushed; see
   [Security checks](contributing.md#security-checks).

## Nightly images

`nightly` is an image of what's coming in the next release, for trying it early.
Label a pull request **nightly** before merging it, and `nightly-on-merge.yml` starts
`release.yml` on `main` once it's in. That builds and scans the image just as for a
release, then updates these tags on GHCR and Docker Hub:

- `nightly`
- `nightly-YYYY-MM-DD`, the UTC date it was built
- `sha-<short commit>`, the commit it was built from

It never touches `latest` or a version's tags. Merging without the label, or labeling
after the merge, publishes nothing.

To publish one by hand, run the workflow on `main`, or on a branch that isn't merged
yet to try that:

```sh
gh workflow run release.yml --repo voc0der/Coldarr --ref main
```

Nothing builds nightly on a schedule. When the Container Scan finds a vulnerability
in it that has a fix, it starts a new nightly of `main` itself.

## Roadmap (not yet implemented)

- Play-history/play-count and request-history (Jellyseerr/
  Overseerr) as scoring inputs (Favorites are already in)
- Ratio-based seeding rules, and sending downloads to different seed drives by label
- Editing policy thresholds (tags, cooldown, score threshold) through the
  GUI, not just tiers/connections/notifications/scheduler
- Translations for the web GUI - it's English-only today, with strings
  written directly into the templates rather than pulled from
  a message catalog. Planned approach is Weblate (hosted, free for open
  source), which would need: extracting GUI strings into a catalog format
  it can translate (e.g. Fluent or gettext), a Weblate component pointed at
  this repo, and a language switcher in the GUI. Not started - no catalog,
  no Weblate project, no switcher yet.
