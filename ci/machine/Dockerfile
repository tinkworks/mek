# syntax=docker/dockerfile:1.7
# A mek machine: what `mek job` runs a job on (docs/machines.md). Built and pushed to Fly's registry
# by deploy.yml beside the server; FlyProvider starts it with MEK_URL and the job's token.

FROM rust:1.100.1-slim-bookworm AS build
WORKDIR /src
# brrrlift at ci/tools.txt's commit, before the source so a change to mek doesn't rebuild it.
ARG BRRRLIFT=cdb74c39947bf0d7527cb91a1ab37ae8c14c3b97
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    cargo install --locked --git https://github.com/tinkworks/brrrlift --rev "${BRRRLIFT}" --root /opt/brrrlift-bin brrrlift \
    && cp /opt/brrrlift-bin/bin/brrrlift /brrrlift
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=bookworm-target,target=/src/target \
    cargo build --locked --profile release -p mek && cp target/release/mek /mek

# Ubuntu, as GitHub's runners and simee's: tenants' C dependencies build here as there. Pinned by digest; what apt
# installs from packages.txt is Ubuntu 24.04's newest at the build. Newer glibc than bookworm's, so /mek runs here.
FROM ubuntu:24.04@sha256:b70dd3c4c01054b2d52f59986b17a9b070612a0a8eee1bc8a8dde885bd120e18
ENV DEBIAN_FRONTEND=noninteractive
COPY ci/machine/packages.txt /tmp/packages.txt
RUN apt-get update \
    && grep -v '^#' /tmp/packages.txt | xargs apt-get install -y --no-install-recommends \
    && rm -rf /var/lib/apt/lists/* /tmp/packages.txt

# Toolchains in /opt/rustup, given to `job`: a machine runs one job and is destroyed, so the job may
# add the toolchain its repository pins (in the network phase) without asking root.
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
COPY ci/machine/toolchains.txt /tmp/toolchains.txt
RUN useradd --create-home --uid 1001 --shell /bin/sh job \
    && grep -v '^#' /tmp/toolchains.txt \
       | xargs -I{} rustup toolchain install {} --no-self-update --profile minimal --component clippy,rustfmt \
    && chown -R job:job /opt/rustup && rm /tmp/toolchains.txt

# cargo-nextest, as ci/tools.txt pins it, checked against ci/tools.sha256.
ARG NEXTEST=0.9.152
COPY ci/tools.sha256 /tmp/tools.sha256
RUN mkdir -p /opt/cargo/bin && cd /tmp \
    && curl -fsSL -o nextest.tar.gz "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${NEXTEST}/cargo-nextest-${NEXTEST}-x86_64-unknown-linux-gnu.tar.gz" \
    && grep " cargo-nextest-${NEXTEST}-x86_64-unknown-linux-gnu.tar.gz\$" tools.sha256 | sed 's/ .*//' | xargs -I{} sh -c 'echo "{}  nextest.tar.gz" | sha256sum -c -' \
    && tar xzf nextest.tar.gz -C /opt/cargo/bin && rm nextest.tar.gz tools.sha256

# The tools mek's machine functions run (crates/mek-github/src/commands.rs), each in its own layer after the
# toolchains so a new one doesn't rebuild them. Versions as ci/tools.txt pins them, checked against ci/tools.sha256
# (a file with no line there fails the build).
ARG SHELLCHECK=0.12.0
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="shellcheck-v${SHELLCHECK}.linux.x86_64.tar.xz" \
    && curl -fsSL -o "$f" "https://github.com/koalaman/shellcheck/releases/download/v${SHELLCHECK}/$f" \
    && sum="$(grep " $f\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xJf "$f" -C /usr/local/bin --strip-components=1 "shellcheck-v${SHELLCHECK}/shellcheck" && rm "$f"
ARG SHFMT=3.14.1
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="shfmt_v${SHFMT}_linux_amd64" \
    && curl -fsSL -o "$f" "https://github.com/mvdan/sh/releases/download/v${SHFMT}/$f" \
    && sum="$(grep " $f\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && install -m 0755 "$f" /usr/local/bin/shfmt && rm "$f"
ARG ACTIONLINT=1.7.12
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="actionlint_${ACTIONLINT}_linux_amd64.tar.gz" \
    && curl -fsSL -o "$f" "https://github.com/rhysd/actionlint/releases/download/v${ACTIONLINT}/$f" \
    && sum="$(grep " $f\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xzf "$f" -C /usr/local/bin actionlint && rm "$f"
ARG ZIZMOR=1.33.1
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="zizmor-x86_64-unknown-linux-gnu.tar.gz" \
    && curl -fsSL -o "$f" "https://github.com/zizmorcore/zizmor/releases/download/v${ZIZMOR}/$f" \
    && sum="$(grep "^[0-9a-f]*  zizmor-${ZIZMOR}-x86_64-unknown-linux-gnu.tar.gz\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xzf "$f" -C /usr/local/bin zizmor && rm "$f"
ARG LLVM_COV=0.9.2
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="cargo-llvm-cov-x86_64-unknown-linux-gnu.tar.gz" \
    && curl -fsSL -o "$f" "https://github.com/taiki-e/cargo-llvm-cov/releases/download/v${LLVM_COV}/$f" \
    && sum="$(grep "^[0-9a-f]*  cargo-llvm-cov-${LLVM_COV}-x86_64-unknown-linux-gnu.tar.gz\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xzf "$f" -C /opt/cargo/bin cargo-llvm-cov && rm "$f"
ARG TYPOS=1.53.0
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="typos-v${TYPOS}-x86_64-unknown-linux-musl.tar.gz" \
    && curl -fsSL -o "$f" "https://github.com/crate-ci/typos/releases/download/v${TYPOS}/$f" \
    && sum="$(grep " $f\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xzf "$f" -C /usr/local/bin ./typos && rm "$f"
# lychee's release names no version in its file name; tools.sha256 does.
ARG LYCHEE=0.24.2
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="lychee-x86_64-unknown-linux-gnu.tar.gz" \
    && curl -fsSL -o "$f" "https://github.com/lycheeverse/lychee/releases/download/lychee-v${LYCHEE}/$f" \
    && sum="$(grep "^[0-9a-f]*  lychee-${LYCHEE}-x86_64-unknown-linux-gnu.tar.gz\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xzf "$f" -C /usr/local/bin --strip-components=1 lychee-x86_64-unknown-linux-gnu/lychee && rm "$f"
# Ubuntu's yamllint, which the pinned one below hides on PATH. It stays for python3-yaml, which it brings and jobs may
# import, and because a change here makes every warm machine pull the cross toolchains below again.
RUN apt-get update && apt-get install -y --no-install-recommends yamllint && rm -rf /var/lib/apt/lists/*

# The cross targets' C toolchains: gcc for aarch64-unknown-linux-gnu, and llvm (llvm-ar, clang-cl's tools) and lld for
# cargo-xwin. A layer of their own after the toolchains, as yamllint's below, so a machine that has the image before
# pulls only this layer, not the toolchains again.
RUN apt-get update && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross lld llvm \
    && rm -rf /var/lib/apt/lists/*
# cargo-xwin, for `target: "x86_64-pc-windows-msvc"`.
ARG XWIN=0.25.0
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="cargo-xwin-v${XWIN}.x86_64-unknown-linux-musl.tar.gz" \
    && curl -fsSL -o "$f" "https://github.com/rust-cross/cargo-xwin/releases/download/v${XWIN}/$f" \
    && sum="$(grep " $f\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xzf "$f" -C /usr/local/bin cargo-xwin && rm "$f"

# jq, which repositories' shell scripts and their tests read JSON with (simee's scripts/ci). Its own layer after the
# others, so a warm machine pulls only this one.
RUN apt-get update && apt-get install -y --no-install-recommends jq && rm -rf /var/lib/apt/lists/*
# repo-rules on PATH, at ci/tools.txt's version, checked against ci/tools.sha256: a repository's own tests of its rules
# (simee's scripts/test-repo-rules.sh) run it, and a job has no network to download it.
ARG REPO_RULES=0.5.1
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="repo-rules-x86_64-unknown-linux-musl-v${REPO_RULES}.tar.gz" \
    && curl -fsSL -o "$f" "https://github.com/tinkworks/repo-rules/releases/download/v${REPO_RULES}/$f" \
    && sum="$(grep " $f\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xzf "$f" -C /usr/local/bin repo-rules && rm "$f"

# brrrlift, and upstream's Cranelift backend for each toolchain in toolchains.txt, where `brrrlift cargo` finds it:
# `test({ codegen: "cranelift" })` runs through it with no network (docs/machines.md). ci/tools.sha256 pins each one: its
# name there has the release's tag, build number included, so a new build is a change of that line alone. brrrlift
# downloads it and names its place; it must have the pinned SHA-256 and be the one a job gets. About 16 MB a toolchain.
# The job owns the directory, so a pin with no backend here installs its own in the network phase.
COPY --from=build /brrrlift /usr/local/bin/brrrlift
ENV BRRRLIFT_HOME=/opt/brrrlift
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 \
    --mount=type=bind,source=ci/machine/toolchains.txt,target=/tmp/toolchains.txt \
    set -e; cd /tmp; f=librustc_codegen_cranelift-x86_64-unknown-linux-gnu.so; \
    for t in $(grep -v '^#' toolchains.txt); do \
      pin="$(grep -E "^[0-9a-f]{64}  brrrlift-rustc-$t-[0-9]+-$f\$" tools.sha256)"; \
      sum="${pin%% *}"; tag="${pin##* brrrlift-}"; tag="${tag%-"$f"}"; \
      so="$(brrrlift install --toolchain "$t" --tag "$tag")"; echo "$sum  $so" | sha256sum -c -; \
      [ "$(brrrlift path --toolchain "$t")" = "$so" ]; \
    done; \
    chown -R job:job "$BRRRLIFT_HOME"

# mek's list: the packages a repository names in its `packages` setting (docs/settings.md), at the versions the list
# pins; a version apt doesn't have fails the build. Each one's programs move to /opt/mek/packages/<name>, and /usr/bin
# has a link in their place: to the script that says which setting names the package, until `mek job` points the links
# of a job's named packages at the programs (apps/mek/src/cmd/job/packages.rs). Near the end, so a machine that has
# the image before pulls only this layer when the list grows.
COPY ci/machine/listed-packages.txt ci/machine/unnamed-package.sh /opt/mek/
RUN cd /opt/mek && apt-get update \
    && grep -v '^#' listed-packages.txt | xargs apt-get install -y --no-install-recommends \
    && mkdir -p packages unnamed \
    && for name in $(grep -v '^#' listed-packages.txt | cut -d= -f1); do \
        sed "s/PACKAGE/$name/" unnamed-package.sh > "unnamed/$name" && chmod 0755 "unnamed/$name" && mkdir "packages/$name" \
        && for program in $(dpkg -L "$name" | grep '^/usr/bin/'); do \
            mv "$program" "packages/$name/" && ln -s "/opt/mek/unnamed/$name" "$program" || exit 1; \
        done || exit 1; \
    done \
    && rm -rf /var/lib/apt/lists/* listed-packages.txt unnamed-package.sh

# Go, for `goFormat` and `goTest`, without its own tests and documentation, removed by path: a tar pattern such as
# `go/doc` also matches the package `go/src/go/doc`. Then every package of the standard library must still build. Its
# layer, and those after it, are near the end so a machine that has the image before pulls only them.
ARG GO=1.27.5
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="go${GO}.linux-amd64.tar.gz" \
    && curl -fsSL -o "$f" "https://go.dev/dl/$f" \
    && sum="$(grep " $f\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xzf "$f" -C /usr/local && rm "$f" && cd /usr/local/go && rm -r api doc misc test \
    && find src -type d -name testdata -prune -exec rm -r {} + && find src -type f -name '*_test.go' -delete \
    && ln -s ../go/bin/go ../go/bin/gofmt /usr/local/bin/ \
    && export GOTOOLCHAIN=local GOPROXY=off GOCACHE=/tmp/go-build HOME=/tmp/go-home \
    && go version && go list -deps std > /dev/null && go build std && go vet go/build go/format \
    && rm -rf /tmp/go-build /tmp/go-home

# uv, for `pythonLint`: it installs the linters a repository's uv.lock pins. Its release names no version in its file
# name; tools.sha256 does.
ARG UV=0.5.0
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 cd /tmp \
    && f="uv-x86_64-unknown-linux-gnu.tar.gz" \
    && curl -fsSL -o "$f" "https://github.com/astral-sh/uv/releases/download/${UV}/$f" \
    && sum="$(grep "^[0-9a-f]*  uv-${UV}-x86_64-unknown-linux-gnu.tar.gz\$" tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  $f" | sha256sum -c - \
    && tar xzf "$f" -C /usr/local/bin --strip-components=1 uv-x86_64-unknown-linux-gnu/uv && rm "$f"

# yamllint for `shellLint`, from PyPI with the two packages it needs, in an environment of its own.
ARG YAMLLINT=1.38.0
RUN --mount=type=bind,source=ci/tools.sha256,target=/tmp/tools.sha256 mkdir /tmp/wheels && cd /tmp/wheels \
    && for f in "py3/y/yamllint/yamllint-${YAMLLINT}-py3-none-any.whl" py3/p/pathspec/pathspec-1.1.1-py3-none-any.whl \
        cp312/p/pyyaml/pyyaml-6.0.5-cp312-cp312-manylinux2014_x86_64.manylinux_2_17_x86_64.manylinux_2_28_x86_64.whl; do \
        curl -fsSLO "https://files.pythonhosted.org/packages/$f" \
        && sum="$(grep " ${f##*/}\$" ../tools.sha256 | cut -d' ' -f1)" && [ -n "$sum" ] && echo "$sum  ${f##*/}" | sha256sum -c - || exit 1; \
    done \
    && uv venv --python /usr/bin/python3 /opt/yamllint && uv pip install --python /opt/yamllint --offline --no-deps ./*.whl \
    && ln -s /opt/yamllint/bin/yamllint /usr/local/bin/yamllint && [ "$(yamllint --version)" = "yamllint ${YAMLLINT}" ] \
    && rm -rf /tmp/wheels /root/.cache/uv

COPY --from=build /mek /usr/local/bin/mek
RUN mkdir /work
WORKDIR /work
# Root, so `mek job` can hand the source to `job` and cut the command off from the network.
ENTRYPOINT ["/usr/local/bin/mek", "job", "--dir", "/work"]
