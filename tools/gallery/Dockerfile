# syntax=docker/dockerfile:1
#
# Coldarr (built from this checkout) plus the gallery's fake drives and fake
# Radarr/Sonarr/Jellyfin/qBittorrent, sharing the container's FUSE mounts.
# Build from the repo root:
#
#   docker build -f tools/gallery/Dockerfile -t coldarr-gallery .
#
# Run with FUSE access (see run.sh):
#
#   docker run --rm --device /dev/fuse --cap-add SYS_ADMIN \
#     --security-opt apparmor=unconfined -p 127.0.0.1:18478:8478 coldarr-gallery

FROM rust:1.101-alpine AS coldarr
RUN apk add --no-cache cmake gcc make musl-dev
WORKDIR /src
# The dependencies alone, so that a change to Coldarr doesn't build them again.
COPY Cargo.toml Cargo.lock build.rs ./
RUN mkdir src && touch src/lib.rs && echo 'fn main() {}' > src/main.rs \
  && cargo build --release --locked --bin coldarr && rm -r src
COPY src/ src/
COPY templates/ templates/
COPY static/ static/
ARG VERSION=dev
RUN touch src/lib.rs src/main.rs \
  && COLDARR_VERSION="${VERSION}" cargo build --release --locked --bin coldarr

FROM rust:1.101-alpine AS gallery
RUN apk add --no-cache musl-dev
WORKDIR /src
# Its dependencies alone, for the same reason.
COPY tools/gallery/Cargo.toml tools/gallery/Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
  && cargo build --release --locked && rm -r src
COPY tools/gallery/src/ src/
RUN touch src/main.rs && cargo build --release --locked

FROM alpine:3.25
RUN apk add --no-cache ca-certificates curl tzdata
COPY --from=coldarr /src/target/release/coldarr /usr/local/bin/
COPY --from=gallery /src/target/release/gallery /usr/local/bin/
COPY tools/gallery/fixture.yaml tools/gallery/coldarr.yaml tools/gallery/entrypoint.sh /gallery/
RUN chmod +x /gallery/entrypoint.sh

# Short settle/resolve timings so an apply lands in about a minute, and a
# scheduler tick long enough that no scheduled task fires mid-capture.
ENV COLDARR_PASSWORD=gallery \
    COLDARR_SETTLE_CHECK_INTERVAL=1s \
    COLDARR_SETTLE_STABLE_CHECKS=2 \
    COLDARR_SETTLE_MAX_WAIT=5m \
    COLDARR_JELLYFIN_RESOLVE_INTERVAL=1s \
    COLDARR_JELLYFIN_RESOLVE_TIMEOUT=1m \
    COLDARR_SCHEDULER_TICK_INTERVAL=24h

EXPOSE 8478
# Disposable screenshot fixture: root and SYS_ADMIN are required to mount fake
# FUSE drives; this image is not the application image and has no real media.
# nosemgrep: dockerfile.security.missing-user-entrypoint.missing-user-entrypoint
ENTRYPOINT ["/gallery/entrypoint.sh"]
