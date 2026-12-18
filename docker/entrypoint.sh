#!/bin/sh
# Prepares the container and starts the Arzeno server (Rust).
# The server runs as root inside the container, with the capabilities the compose file leaves it; everything the
# agent starts (shell, hooks, MCP servers, ripgrep, git, Chromium) runs as PUID:PGID, which cannot read /data.
set -eu

PUID="${PUID:-1000}"
PGID="${PGID:-1000}"
export PUID PGID
DATA="${ARZENO_DATA_DIR:-/data}"
AGENT_HOME="${ARZENO_AGENT_HOME:-/agent-home}"
PROJECTS="${ARZENO_PROJECTS_ROOT:-/projects}"

if [ "$(id -u)" = "0" ]; then
  getent group "$PGID" >/dev/null 2>&1 || groupadd -g "$PGID" agent
  getent passwd "$PUID" >/dev/null 2>&1 || useradd -u "$PUID" -g "$PGID" -d "$AGENT_HOME" -M -s /bin/bash agent
  mkdir -p "$DATA" "$AGENT_HOME" "$PROJECTS"
  # Account, sessions, keys and settings: the server's only.
  chown root:root "$DATA"
  chmod 700 "$DATA"
  # The agent's home (browser profile, caches, scratch files) belongs to the agent's user; it is small.
  chown -R "$PUID:$PGID" "$AGENT_HOME"
  # No browser runs yet: a profile lock left by the previous container (another host name) would stop Chromium.
  mkdir -p "$AGENT_HOME/browser-profile" "$AGENT_HOME/tmp" && chown "$PUID:$PGID" "$AGENT_HOME/browser-profile" "$AGENT_HOME/tmp"
  rm -f "$AGENT_HOME"/browser-profile/SingletonLock "$AGENT_HOME"/browser-profile/SingletonSocket "$AGENT_HOME"/browser-profile/SingletonCookie
  # A new, empty projects volume is created by Docker as root: hand over the top folder only (never -R on projects).
  if [ "$(stat -c %u "$PROJECTS")" = "0" ]; then
    chown "$PUID:$PGID" "$PROJECTS"
  fi
  if ! setpriv --reuid="$PUID" --regid="$PGID" --clear-groups test -w "$PROJECTS"; then
    echo "WARNING: user $PUID cannot write to $PROJECTS: the agent will not be able to change files. Check PUID/PGID and the volume's owner." >&2
  fi
else
  echo "NOTE: not started as root, so the agent runs as the server's own user and could read $DATA." >&2
fi

exec /app/arzeno
