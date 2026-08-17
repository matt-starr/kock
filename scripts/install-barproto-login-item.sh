#!/usr/bin/env bash
set -euo pipefail

# Installs the LaunchAgent that starts barproto at login. RunAtLoad only, no
# KeepAlive — it launches once when you log in and is otherwise left alone,
# so it doesn't fight the manual pkill-then-relaunch cycle used during
# development.

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LABEL="com.mattstarr.barproto"
SRC="$ROOT/barproto/$LABEL.plist"
DEST="$HOME/Library/LaunchAgents/$LABEL.plist"

mkdir -p "$HOME/Library/LaunchAgents"
cp "$SRC" "$DEST"

launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$DEST"
launchctl enable "gui/$(id -u)/$LABEL"

echo "installed login item: $DEST"
