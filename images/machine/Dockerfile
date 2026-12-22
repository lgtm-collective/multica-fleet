# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
# hadolint global ignore=DL3008,DL3016,DL4006,SC2016
#
# Multica agent runtime: the Multica daemon with Claude Code, Codex, Pi and Oh My Pi,
# Docker-in-Docker, Nix, Chrome for Testing + Playwright, gh, tea and the Azure CLI with the
# Azure DevOps extension.
# Layers go from rarely to often changing: apt, Docker, Chrome, Nix/Node, release binaries, browser
# npm packages, agent CLIs (almost daily), Multica.

# Multica CLI/daemon: static Go binary of the backend image; its tag is the image version.
FROM ghcr.io/multica-ai/multica-backend:v0.17.0@sha256:a48bf09544fbe67a1fbd9e7a7e1b378c30e8b493dab3502a2ceef894343eecb0 AS multica
# Nix: the official image ships a complete single-user store in /nix.
FROM docker.io/nixos/nix:2.36.1@sha256:c6d705b3a31501522d4492c4c136d785618a593ea0f30a6be1cbf3e5d8e0fc90 AS nix
FROM docker.io/library/node:26.15.1-bookworm-slim@sha256:91800df00693b328158b9ed5ed77eb28d63afdba500fed37789eed57dc17e214 AS node
FROM ghcr.io/astral-sh/uv:0.14.0@sha256:63f073253f2826c7776cfd6072c08003422c4ada0ed87c7edc734ad2358f2c7f AS uv

# fleet-agent (Rust) from the multica-fleet workspace: build with
#   docker build --build-context fleet=. images/machine
# dependencies in their own layer (cargo-chef, see images/portal/Dockerfile)
FROM docker.io/library/rust:1-trixie AS fleet-chef
RUN cargo install cargo-chef --locked
WORKDIR /src
FROM fleet-chef AS fleet-plan
COPY --from=fleet Cargo.toml Cargo.lock ./
COPY --from=fleet crates ./crates
RUN cargo chef prepare --recipe-path recipe.json
FROM fleet-chef AS fleet-agent
COPY --from=fleet-plan /src/recipe.json recipe.json
RUN cargo chef cook --release --locked -p fleet-agent --recipe-path recipe.json
COPY --from=fleet Cargo.toml Cargo.lock ./
COPY --from=fleet crates ./crates
RUN cargo build --release --locked -p fleet-agent && install -D -m 0755 target/release/fleet-agent /out/fleet-agent

FROM docker.io/library/ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
ENV DEBIAN_FRONTEND=noninteractive \
    LANG=C.UTF-8 \
    LC_ALL=C.UTF-8 \
    TZ=Etc/UTC

# --- OS packages -----------------------------------------------------------------------------------
RUN apt-get update; \
  apt-get install -y --no-install-recommends \
    ca-certificates curl wget gnupg less file procps psmisc tini util-linux e2fsprogs bash-completion tzdata \
    git git-lfs openssh-client \
    vim tmux \
    jq yq ripgrep fd-find rsync sqlite3 zip unzip xz-utils zstd \
    build-essential pkg-config python3 python3-venv python3-pip \
    bubblewrap socat \
    dnsutils iputils-ping netcat-openbsd iproute2 strace \
    uidmap slirp4netns passt fuse-overlayfs iptables \
    xvfb xauth fonts-liberation fonts-noto-color-emoji fonts-dejavu-core; \
  ln -s /usr/bin/fdfind /usr/local/bin/fd; \
  install -m 0755 -d /etc/apt/keyrings; \
  rm -rf /var/lib/apt/lists/*

# --- Azure CLI + Azure DevOps extension (PAT only, no az login) -----------------------------------
# Microsoft's signed apt repository (resolute matches the Ubuntu 26.04 base), package version pinned.
# The azure-devops extension is installed system-wide from the pinned release wheel, so `az devops`
# works offline without per-user extension installs and reads AZURE_DEVOPS_EXT_PAT (never `az login`).
# renovate: datasource=github-releases depName=Azure/azure-cli extractVersion=^azure-cli-(?<version>.+)$
ARG AZURE_CLI_VERSION=2.94.1
ARG AZURE_DEVOPS_EXTENSION_VERSION=1.0.12
ARG AZURE_DEVOPS_EXTENSION_RELEASE=20261117.1
ARG AZURE_DEVOPS_EXTENSION_SHA256=03ad7844323e6cb3c675b1a697af833683b0f6d720f113ba5206f83cdcb88755
RUN . /etc/os-release; \
  install -m 0755 -d /etc/apt/keyrings; \
  curl -fsSL https://packages.microsoft.com/keys/microsoft.asc | gpg --dearmor -o /etc/apt/keyrings/microsoft.gpg; \
  chmod 0644 /etc/apt/keyrings/microsoft.gpg; \
  printf 'Types: deb\nURIs: https://packages.microsoft.com/repos/azure-cli/\nSuites: %s\nComponents: main\nArchitectures: %s\nSigned-By: /etc/apt/keyrings/microsoft.gpg\n' \
    "${VERSION_CODENAME}" "$(dpkg --print-architecture)" > /etc/apt/sources.list.d/azure-cli.sources; \
  apt-get update; \
  apt-get install -y --no-install-recommends "azure-cli=${AZURE_CLI_VERSION}-1~${VERSION_CODENAME}"; \
  rm -rf /var/lib/apt/lists/*; \
  whl="azure_devops-${AZURE_DEVOPS_EXTENSION_VERSION}-py2.py3-none-any.whl"; \
  curl -fsSL -o "/tmp/$whl" \
    "https://github.com/Azure/azure-devops-cli-extension/releases/download/${AZURE_DEVOPS_EXTENSION_RELEASE}/$whl"; \
  echo "${AZURE_DEVOPS_EXTENSION_SHA256}  /tmp/$whl" | sha256sum -c -; \
  AZURE_CONFIG_DIR=/tmp/azure-cli-config AZURE_CORE_COLLECT_TELEMETRY=no PIP_BREAK_SYSTEM_PACKAGES=1 \
    az extension add --source "/tmp/$whl" --system --yes; \
  rm -rf "/tmp/$whl" /tmp/azure-cli-config /root/.cache/pip; \
  az --version | head -n1; \
  az extension show --name azure-devops --query version -o tsv

# --- Docker engine (rootful + rootless) -------------------------------------------------------------
# renovate: datasource=github-releases depName=moby/moby extractVersion=^docker-v(?<version>.+)$
ARG DOCKER_VERSION=29.10.2
RUN . /etc/os-release; \
  curl -fsSL https://download.docker.com/linux/ubuntu/gpg -o /etc/apt/keyrings/docker.asc; \
  echo "deb [arch=amd64 signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/ubuntu ${VERSION_CODENAME} stable" \
    > /etc/apt/sources.list.d/docker.list; \
  apt-get update; \
  v="5:${DOCKER_VERSION}-1~ubuntu.${VERSION_ID}~${VERSION_CODENAME}"; \
  apt-get install -y --no-install-recommends \
    "docker-ce=$v" "docker-ce-cli=$v" "docker-ce-rootless-extras=$v" \
    containerd.io docker-buildx-plugin docker-compose-plugin; \
  rm -rf /var/lib/apt/lists/*; \
  docker --version; docker buildx version; docker compose version; rootlesskit --version

# --- Chrome for Testing ----------------------------------------------------------------------------
# Archived per version (unlike the google-chrome .deb), no auto-update. Installed behind the default
# Chrome path /opt/google/chrome/chrome, so Playwright (channel "chrome") and chrome-devtools-mcp find
# it without configuration. deb.deps in the archive lists the runtime libraries.
# renovate: datasource=custom.chrome-for-testing depName=chrome-for-testing versioning=loose
ARG CHROME_VERSION=160.0.8195.19
COPY rootfs/usr/local/lib/multica-agent-runtime/chrome-wrapper.sh /tmp/chrome-wrapper.sh
RUN curl -fsSL -o /tmp/chrome.zip \
    "https://storage.googleapis.com/chrome-for-testing-public/${CHROME_VERSION}/linux64/chrome-linux64.zip"; \
  unzip -q /tmp/chrome.zip -d /opt; \
  mv /opt/chrome-linux64 /opt/chrome-for-testing; \
  mapfile -t wanted < <(sed -E 's/ *\|.*//; s/ *\(.*\)//' /opt/chrome-for-testing/deb.deps | sort -u); \
  apt-get update; \
  # deb.deps uses pre-t64 names; since Ubuntu 24.04 several are virtual (libasound2 -> libasound2t64)
  deps=(); \
  for d in "${wanted[@]}"; do \
    if [ "$(apt-cache policy "$d" | sed -n 's/ *Candidate: //p')" != "(none)" ]; then deps+=("$d"); continue; fi; \
    p=$(apt-cache showpkg "$d" | sed -n '/^Reverse Provides:/,$p' | awk 'NR > 1 {print $1}' | grep -m1 t64 || true); \
    [ -n "$p" ] || { echo "no package for $d" >&2; exit 1; }; \
    deps+=("$p"); \
  done; \
  apt-get install -y --no-install-recommends "${deps[@]}"; \
  rm -rf /var/lib/apt/lists/* /tmp/chrome.zip; \
  install -D -m 0755 /tmp/chrome-wrapper.sh /opt/google/chrome/chrome; \
  rm /tmp/chrome-wrapper.sh; \
  for n in google-chrome google-chrome-stable chrome chromium; do ln -s /opt/google/chrome/chrome "/usr/local/bin/$n"; done; \
  /opt/chrome-for-testing/chrome --version

# --- Nix, Node, uv ---------------------------------------------------------------------------------
# Nix single-user: /nix owned by uid 1000 (the agent), no daemon.
COPY --from=nix --chown=1000:1000 /nix /nix
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
COPY --from=uv /uv /uvx /usr/local/bin/
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm; \
  ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx; \
  node --version; npm --version; uv --version

# --- Release binaries: gh, tea ---------------------------------------------------------------------
# renovate-digest: depName=cli/cli
ARG GH_VERSION=v2.107.0
ARG GH_SHA256=3ff57ee1d323cf8ccb836f8fa4e59b9490aec0ebf596478e90f2ddd796bbb270
# gitea.com publishes a .sha256 per asset; it is checked at build time
# renovate: datasource=gitea-releases depName=gitea/tea registryUrl=https://gitea.com
ARG TEA_VERSION=v0.16.0
WORKDIR /tmp/build
RUN \
  gh_v="${GH_VERSION#v}"; \
  curl -fsSL -o gh.tgz "https://github.com/cli/cli/releases/download/${GH_VERSION}/gh_${gh_v}_linux_amd64.tar.gz"; \
  echo "${GH_SHA256}  gh.tgz" | sha256sum -c -; \
  tar -xzf gh.tgz; \
  install -m 0755 "gh_${gh_v}_linux_amd64/bin/gh" /usr/local/bin/gh; \
  tea_f="tea-${TEA_VERSION#v}-linux-amd64.xz"; \
  curl -fsSL -o "$tea_f" "https://gitea.com/gitea/tea/releases/download/${TEA_VERSION}/${tea_f}"; \
  curl -fsSL -o "$tea_f.sha256" "https://gitea.com/gitea/tea/releases/download/${TEA_VERSION}/${tea_f}.sha256"; \
  sha256sum -c "$tea_f.sha256"; \
  xz -d "$tea_f"; \
  install -m 0755 "${tea_f%.xz}" /usr/local/bin/tea; \
  rm -rf /tmp/build/*; \
  gh --version; tea --version
# --- OmniSession (session bundle/import engine for handoff across CLIs) ---------------------------
# renovate: datasource=github-releases depName=bvolpato/omnisession
ARG OMNI_VERSION=v0.10.8
# Verify against the release's published SHA256SUMS (as tea does) so Renovate can bump the version
# without a manually maintained checksum; the file is fetched from the same pinned release tag.
RUN set -eux; \
  cd /tmp; \
  curl -fsSL -o omni-linux-x86_64.tar.gz "https://github.com/bvolpato/omnisession/releases/download/${OMNI_VERSION}/omni-linux-x86_64.tar.gz"; \
  curl -fsSL -o omni-SHA256SUMS "https://github.com/bvolpato/omnisession/releases/download/${OMNI_VERSION}/SHA256SUMS"; \
  grep ' omni-linux-x86_64.tar.gz$' omni-SHA256SUMS | sha256sum -c -; \
  tar -xzf omni-linux-x86_64.tar.gz; \
  if [ -f /tmp/omni ]; then install -m 0755 /tmp/omni /usr/local/bin/omni; \
  else f=$(find /tmp -maxdepth 2 -type f -name omni | head -1); install -m 0755 "$f" /usr/local/bin/omni; fi; \
  rm -rf /tmp/omni*; omni --version

WORKDIR /

# --- Browser automation: Playwright test runner, MCP servers, pnpm ---------------------------------
# @playwright/test brings the `playwright` CLI; @playwright/mcp pins its own playwright-core.
# Browsers dir owned by the agent, so `playwright install <browser>` works at runtime.
# renovate: datasource=npm depName=@playwright/test
ARG PLAYWRIGHT_VERSION=1.66.1
# renovate: datasource=npm depName=@playwright/mcp
ARG PLAYWRIGHT_MCP_VERSION=0.0.88
# renovate: datasource=npm depName=chrome-devtools-mcp
ARG CHROME_DEVTOOLS_MCP_VERSION=1.17.0
# renovate: datasource=npm depName=pnpm
ARG PNPM_VERSION=12.30.1
# terminal of the management web UI (served from node_modules, no build step)
# renovate: datasource=npm depName=@xterm/xterm
ARG XTERM_VERSION=6.0.0
# renovate: datasource=npm depName=@xterm/addon-fit
ARG XTERM_FIT_VERSION=0.11.0
ENV PLAYWRIGHT_BROWSERS_PATH=/opt/ms-playwright
RUN npm install --global --prefix /usr/local --no-fund --no-audit \
    "@playwright/test@${PLAYWRIGHT_VERSION}" \
    "@playwright/mcp@${PLAYWRIGHT_MCP_VERSION}" \
    "chrome-devtools-mcp@${CHROME_DEVTOOLS_MCP_VERSION}" \
    "pnpm@${PNPM_VERSION}" \
    "@xterm/xterm@${XTERM_VERSION}" "@xterm/addon-fit@${XTERM_FIT_VERSION}"; \
  test -f /usr/local/lib/node_modules/@xterm/xterm/lib/xterm.js; \
  playwright install ffmpeg; \
  chown -R 1000:1000 /opt/ms-playwright; \
  npm cache clean --force; \
  playwright --version; pnpm --version

# --- Agent CLIs (change almost daily, so near the end) ---------------------------------------------
# renovate: datasource=npm depName=@anthropic-ai/claude-code
ARG CLAUDE_CODE_VERSION=2.1.353
# renovate: datasource=npm depName=@openai/codex
ARG CODEX_VERSION=0.179.0
# renovate: datasource=npm depName=@earendil-works/pi-coding-agent
ARG PI_VERSION=1.10.0
# Oh My Pi: the npm package needs Bun, so the standalone release binary instead (~280 MB)
# renovate-digest: depName=can1357/oh-my-pi
ARG OMP_VERSION=v19.6.0
ARG OMP_SHA256=7e2a5ce837f9924b7f7f3fbd5f74577fdccf08f97e42876d4481472e27c26d7c
# AGENTS: which CLIs to install (the Multica daemon registers one runtime per CLI it finds)
ARG AGENTS="claude codex pi omp"
RUN pkgs=(); \
  for a in $AGENTS; do \
    case "$a" in \
      claude) pkgs+=("@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}") ;; \
      codex) pkgs+=("@openai/codex@${CODEX_VERSION}") ;; \
      pi) pkgs+=("@earendil-works/pi-coding-agent@${PI_VERSION}") ;; \
      omp) \
        curl -fsSL -o /tmp/omp "https://github.com/can1357/oh-my-pi/releases/download/${OMP_VERSION}/omp-linux-x64"; \
        echo "${OMP_SHA256}  /tmp/omp" | sha256sum -c -; \
        install -m 0755 /tmp/omp /usr/local/bin/omp; \
        rm -f /tmp/omp ;; \
      *) echo "unknown agent: $a" >&2; exit 1 ;; \
    esac; \
  done; \
  if [ "${#pkgs[@]}" -gt 0 ]; then npm install --global --prefix /usr/local --no-fund --no-audit "${pkgs[@]}"; fi; \
  npm cache clean --force

COPY --from=multica /app/multica /usr/local/bin/multica
# Multica's license (redistributed binary) and fleet-agent
COPY licenses/MULTICA-LICENSE /usr/share/doc/multica/LICENSE
COPY --from=fleet-agent /out/fleet-agent /usr/local/bin/fleet-agent

# --- User, configuration, scripts ------------------------------------------------------------------
# uid 1000 is `ubuntu` in the base image; replace it with `agent`. Subordinate ids for rootless
# Docker; the entrypoint (when started as root) shrinks them inside a small user namespace.
RUN userdel -r ubuntu 2>/dev/null || true; \
  groupadd -g 1000 agent; \
  useradd -u 1000 -g 1000 -G docker -d /home/agent -s /bin/bash -M agent; \
  echo 'agent:100000:65536' > /etc/subuid; \
  echo 'agent:100000:65536' > /etc/subgid; \
  install -d -o 1000 -g 1000 -m 0755 /home/agent /data; \
  install -d -o 1000 -g 1000 -m 0700 /run/agent; \
  install -d -m 0755 /etc/nix /etc/multica-agent-runtime

COPY rootfs/ /
RUN chmod 0755 /usr/local/bin/entrypoint.sh /usr/local/bin/runtime-doctor /usr/local/bin/agent-sandbox \
    /usr/local/bin/multica-cold-resume /usr/local/bin/agent-env-profile /usr/local/bin/fleet-history \
    /usr/local/lib/multica-agent-runtime/*.sh \
    /usr/local/lib/multica-agent-runtime/sandbox-bin/* /usr/local/lib/multica-agent-runtime/guard-bin/* \
    /usr/local/lib/multica-agent-runtime/profile-bin/* /usr/local/lib/multica-agent-runtime/multica-bin/*; \
  chmod -R a+rX /etc/agent-skel /etc/nix /etc/profile.d /usr/share/doc/multica-agent-runtime; \
  ln -s /usr/local/bin/runtime-doctor /usr/local/bin/doctor; \
  /usr/local/lib/multica-agent-runtime/versions.sh > /etc/multica-agent-runtime/versions.json; \
  cat /etc/multica-agent-runtime/versions.json

# Set late: npm_config_prefix would redirect the global installs above into the agent's home.
# PATH: the agent's own installs first, Nix appended (the distro tools stay first).
ENV HOME=/home/agent \
    USER=agent \
    PATH=/home/agent/.local/bin:/home/agent/.nix-profile/bin:${PATH}:/nix/var/nix/profiles/default/bin \
    NODE_PATH=/usr/local/lib/node_modules \
    npm_config_prefix=/home/agent/.local \
    npm_config_update_notifier=false \
    XDG_RUNTIME_DIR=/run/agent \
    DOCKER_HOST=unix:///run/agent/docker.sock \
    CLAUDE_CONFIG_DIR=/home/agent/.claude \
    DISABLE_AUTOUPDATER=1 \
    MULTICA_DAEMON_AUTO_UPDATE=false \
    MULTICA_WORKSPACES_ROOT=/data/workspaces \
    MULTICA_AGENT_TEMP_BASE=/data/tmp \
    SCCACHE_DIR=/data/cache/sccache \
    EDITOR=vim \
    VISUAL=vim \
    TINI_SUBREAPER=1

USER 1000:1000
WORKDIR /home/agent
# Build-time checks as the agent; tests/smoke.sh covers the runtime environment.
RUN set -eux; \
  HOME="$(mktemp -d)"; export HOME; \
  test -r /etc/nix/nix.conf; \
  nix config show experimental-features | grep -q flakes; \
  nix eval --expr '1 + 1'; \
  multica version; claude --version || true; command -v codex pi omp claude omni az || true; \
  az --version | head -n1; az extension show --name azure-devops --query version -o tsv; \
  rm -rf "$HOME"

ENTRYPOINT ["/usr/bin/tini", "-g", "--", "/usr/local/bin/entrypoint.sh"]
CMD ["daemon"]

LABEL org.opencontainers.image.title="multica-fleet-machine" \
      org.opencontainers.image.description="multica-fleet machine: Multica agent daemon with Claude Code, Codex, Pi, Oh My Pi, Azure CLI, Docker-in-Docker, Nix and Chrome" \
      org.opencontainers.image.licenses="MIT"
