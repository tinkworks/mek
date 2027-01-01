# syntax=docker/dockerfile:1.7
# Where the served app (/app) comes from: the `app` stage below builds it. An earlier mek image instead
# (`--build-arg APP_FROM=registry.fly.io/mek:<tag>`) skips the web and first-frame stages, whose cold build
# takes over an hour on Fly's builder: for a deploy that can't wait for them.
ARG APP_FROM=app
# Where /mek comes from: the `build` stage below compiles it. `--build-arg MEK_FROM=prebuilt` takes ci/prebuilt/mek
# instead, which deploy.yml built before (scripts/ci/build-mek.sh).
ARG MEK_FROM=build
# Multi-stage build with BuildKit cache mounts: the cargo registry, git checkouts and target dir
# persist between builds, so a source-only change recompiles just the workspace crates.

# This stage is the same in ci/machine/Dockerfile, and a deploy gives both the same build arguments (fly.toml,
# ci/machine/fly.toml): the builder compiles mek once, for the machines' image, and takes it from its cache here. An e2e
# test compares the two. Debian bookworm, because its glibc is older than that of both images that /mek runs in.
# A target cache holds host binaries linked against one glibc: every target mount names its release.
FROM rust:1.100.1-slim-bookworm AS build
# `dist` (thin LTO, 1 CGU) is the smallest; `--build-arg PROFILE=release` builds faster.
# fly.toml sets both of these for the deployed image.
ARG PROFILE=dist
# OpenTelemetry, Postgres and Valkey. `--build-arg FEATURES=` for none.
ARG FEATURES=full
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=bookworm-target,target=/src/target \
    cargo build --locked --profile "$PROFILE" -p mek --features "$FEATURES" && cp "target/$PROFILE/mek" /mek

# The app's first frame as static HTML, light and dark (app/README.md, "First load"): a debug desktop
# build lays the app out without a GPU (`--html`). Its own stage, so it builds beside the wasm. Rune and the
# rest build at opt-level 0 here, not the 2 that app/Cargo.toml gives a window you use: 214 s on a cold
# builder where 500 s, and the same HTML byte for byte (docs/hosting.md, "The web app's build").
FROM rust:1.100.1-slim-trixie AS first
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=first-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=first-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=trixie-first-app-target,target=/src/app/target \
    cd app && mkdir /first \
    && for theme in light dark; do \
        cargo run --locked --config 'profile.dev.package."*".opt-level=0' -- --scene live --html "/first/$theme.html" --theme "$theme" \
            --html-widths 360,768,1024,1440 --html-template web/first-frame.html || exit 1; \
    done

# The app's web build (app/README.md, "Build"), served under /app/ by `mek serve --app-dir`. Its own
# stage, so BuildKit builds it beside the server. It takes Rune's `web-build.sh` and `rune` CLI from a
# checkout of the revision app/Cargo.toml pins, which must name the same one.
FROM rust:1.100.1-slim-trixie AS web
ARG RUNE_REV=85ff08c8e227c109537c6e6c2aa177ff53583ddd
ARG WASM_BINDGEN=0.2.129
# Python 3.13 (trixie's) for web-build.sh, with Brotli for app/web/finish.py; git for the Rune
# checkout and the app's git dependencies.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git python3 python3-brotli \
    && rm -rf /var/lib/apt/lists/*
# The image's toolchain for every build, Rune's checkout included (its rust-toolchain.toml names another).
ENV RUSTUP_TOOLCHAIN=1.100.1
# Its own cargo caches: cargo locks them in CARGO_HOME, outside the mounts, so the `build` stage
# running beside this one must never share them.
RUN rustup target add wasm32-unknown-unknown
RUN --mount=type=cache,id=web-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=web-cargo-git,target=/usr/local/cargo/git \
    cargo install --locked --root /tools wasm-bindgen-cli --version "$WASM_BINDGEN"
WORKDIR /rune
RUN git init -q . \
    && git fetch -q --depth 1 https://github.com/anomalyco/rune "$RUNE_REV" \
    && git checkout -q FETCH_HEAD
RUN --mount=type=cache,id=web-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=web-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=trixie-rune-target,target=/rune/target \
    cargo build --locked --release -p rune-cli && cp target/release/rune /tools/bin/rune
WORKDIR /src
COPY . .
RUN grep -q "rev = \"$RUNE_REV\"" app/Cargo.toml || { echo "app/Cargo.toml pins another Rune revision than RUNE_REV" >&2; exit 1; }
RUN --mount=type=cache,id=web-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=web-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=trixie-web-target,target=/src/app/target \
    cd app && PATH="/tools/bin:$PATH" RUNE_CLI=/tools/bin/rune /rune/scripts/web-build.sh mek-app --split --dual-gpu --webgl-lto fat --out /web
# The page with the first frame and the preloads, and a Brotli and a gzip copy of every file mek serves.
COPY --from=first /first /first
RUN python3 app/web/finish.py /web --first-light /first/light.html --first-dark /first/dark.html

FROM scratch AS app
COPY --from=web /web /app

FROM ${APP_FROM} AS served

FROM scratch AS prebuilt
COPY ci/prebuilt/mek /mek

FROM ${MEK_FROM} AS binary

# Debian slim, not distroless: the git mirrors run `git` itself (#51, the owner's choice in #184).
# Its glibc is newer than the build stage's, so /mek runs here.
FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
COPY --from=binary /mek /mek
COPY --from=served /app /app
# The app under /app/ (crates/mek-server/src/app.rs), behind Cloudflare Access when it is configured.
ENV MEK_APP_DIR=/app
EXPOSE 8080
ENV MEK_ADDR=0.0.0.0:8080
# The machine starts as root. The entrypoint gives the mirrors' directory to the
# unprivileged user distroless used (65532) and then runs mek as that user, never as root.
COPY ci/entrypoint.sh /entrypoint.sh
ENTRYPOINT ["/entrypoint.sh"]
