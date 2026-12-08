#!/usr/bin/env bash
set -euo pipefail

# Installs the LaunchAgent that starts kock at login. RunAtLoad only, no
# KeepAlive — it launches once when you log in and is otherwise left alone,
# so it doesn't fight restarts during development (use
# `launchctl kickstart -k gui/$(id -u)/com.starryware.kock`).
#
# The plist is generated here rather than shipped in the repo because it has to
# point at the absolute path of the installed app, which depends on $HOME.

LABEL="com.starryware.kock"
APP_BINARY="$HOME/Applications/kock.app/Contents/MacOS/kock"
DEST="$HOME/Library/LaunchAgents/$LABEL.plist"

mkdir -p "$HOME/Library/LaunchAgents"
cat > "$DEST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$LABEL</string>
    <key>ProgramArguments</key>
    <array>
        <string>$APP_BINARY</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
PLIST
plutil -lint "$DEST" >/dev/null

launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$DEST"
launchctl enable "gui/$(id -u)/$LABEL"

echo "installed login item: $DEST"
