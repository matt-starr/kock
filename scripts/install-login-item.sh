#!/usr/bin/env bash
set -euo pipefail

# Installs the LaunchAgent that starts kock at login. RunAtLoad only, no
# KeepAlive — it launches once when you log in and is otherwise left alone,
# so it doesn't fight restarts during development (use
# `launchctl kickstart -k gui/$(id -u)/com.mattstarr.kock`).

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LABEL="com.mattstarr.kock"
SRC="$ROOT/$LABEL.plist"
DEST="$HOME/Library/LaunchAgents/$LABEL.plist"

mkdir -p "$HOME/Library/LaunchAgents"
cp "$SRC" "$DEST"

launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$DEST"
launchctl enable "gui/$(id -u)/$LABEL"

echo "installed login item: $DEST"
