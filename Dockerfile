# Arzeno server in Rust: one binary plus the built web UI.
#   docker build -t arzeno-rust .
#   docker run -d -p 8765:8765 -v arzeno-data:/data -v arzeno-projects:/projects -v arzeno-agent:/agent-home arzeno-rust
# The first start prints a one-time password in the log (docker logs <container>) to create the account.
FROM node:22-bookworm-slim AS ui
WORKDIR /ui
COPY frontend/package.json frontend/package-lock.json* ./
RUN npm ci --no-audit --no-fund || npm install --no-audit --no-fund
COPY frontend/ ./
RUN mkdir -p /web && sed -i "s#'../web'#'/web'#" webpack.config.js && npx webpack --mode production

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

# Node as the base, like the TypeScript image: MCP servers and skills (npx) run on it, and the agent's projects often need it.
FROM node:22-bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      tini ca-certificates bash git openssh-client ripgrep curl procps bubblewrap \
      chromium fonts-liberation fonts-noto-color-emoji \
 && rm -rf /var/lib/apt/lists/* \
 && git config --system --add safe.directory '*'
# Toolchain for projects the agent builds (cargo, pip and npm packages with native parts), the debugging tools, and the
# Docker client. The client does nothing until a Docker socket is mounted.
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential pkg-config libssl-dev cmake python3 python3-dev python3-pip python3-venv \
      unzip zip wget file jq strace sqlite3 iputils-ping dnsutils libicu72 \
 && install -m 0755 -d /etc/apt/keyrings \
 && curl -fsSL https://download.docker.com/linux/debian/gpg -o /etc/apt/keyrings/docker.asc \
 && echo "deb [signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/debian bookworm stable" > /etc/apt/sources.list.d/docker.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends docker-ce-cli docker-compose-plugin docker-buildx-plugin \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /src/target/release/arzeno /app/arzeno
COPY --from=ui /web /app/web
COPY LICENSE THIRD_PARTY_NOTICES.md /app/
COPY docker/entrypoint.sh /usr/local/bin/arzeno-entrypoint
RUN sed -i 's/\r$//' /usr/local/bin/arzeno-entrypoint && chmod 755 /usr/local/bin/arzeno-entrypoint

LABEL org.opencontainers.image.title="Arzeno (Rust)" \
      org.opencontainers.image.description="Arzeno, the autonomous coding agent: Rust server and web UI" \
      org.opencontainers.image.licenses="LicenseRef-Arzeno-Free-Personal-Use" \
      org.opencontainers.image.source="https://github.com/dumitruiuga/arzeno-r"

ENV HOME=/data/home \
    ARZENO_PROJECTS_ROOT=/projects \
    ARZENO_DATA_DIR=/data \
    ARZENO_AGENT_HOME=/agent-home \
    ARZENO_AGENT_TEMP=/agent-home/tmp \
    ARZENO_HOST=0.0.0.0 \
    ARZENO_PORT=8765 \
    ARZENO_WEB_ROOT=/app/web \
    ARZENO_BROWSER=/usr/bin/chromium \
    ARZENO_BROWSER_HEADLESS=1 \
    ARZENO_BROWSER_PROFILE=/agent-home/browser-profile \
    ARZENO_BROWSER_ARGS="--no-sandbox --disable-dev-shm-usage --disable-gpu"

VOLUME ["/projects", "/data", "/agent-home"]
EXPOSE 8765
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s CMD curl -fsS http://127.0.0.1:8765/healthz || exit 1
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/arzeno-entrypoint"]
