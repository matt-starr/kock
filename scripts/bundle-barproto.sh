#!/usr/bin/env bash
set -euo pipefail

# TCC (the Accessibility permission database) keys the grant to this exact
# signing identity + this exact bundle path. Keep both fixed across rebuilds,
# or you'll have to re-approve barproto in System Settings > Privacy & Security
# > Accessibility every single time. Same reasoning as scripts/bundle.sh (axrecon).
SIGNING_IDENTITY="taskbar-proto-dev"
APP_PATH="$HOME/Applications/barproto.app"
SERVICE="gui/$(id -u)/com.mattstarr.barproto"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

cd "$ROOT/barproto"
cargo build --release

# Stop the running bar *before* touching the bundle. Both the `cp` and the `codesign`
# below rewrite Contents/MacOS/barproto in place, and doing that while the old process
# still has those pages mapped invalidates their signature — the kernel kills it, and
# the stale cdhash it caches for that path takes the *next* launch down too. That shows
# up as `last exit reason = OS_REASON_CODESIGNING` in `launchctl print`, and the bar just
# silently never comes back. The plist has no KeepAlive, so nothing restarts it until the
# kickstart at the end of this script.
if launchctl print "$SERVICE" >/dev/null 2>&1; then
    launchctl kill SIGTERM "$SERVICE" 2>/dev/null || true
    # SIGTERM isn't instant, and writing while it's still winding down is the very thing
    # above. Bounded so a wedged process can't hang the script forever.
    for _ in $(seq 20); do
        pgrep -qf "$APP_PATH/Contents/MacOS/barproto" || break
        sleep 0.1
    done
fi

mkdir -p "$APP_PATH/Contents/MacOS"
cp target/release/barproto "$APP_PATH/Contents/MacOS/barproto"
cp Info.plist "$APP_PATH/Contents/Info.plist"

codesign --force --deep --sign "$SIGNING_IDENTITY" "$APP_PATH"
codesign --verify --verbose "$APP_PATH"

# Only when the agent is actually loaded — a first-time install has no service to start
# yet, and that's what install-barproto-login-item.sh is for.
if launchctl print "$SERVICE" >/dev/null 2>&1; then
    launchctl kickstart -k "$SERVICE"
    echo "installed + signed + restarted: $APP_PATH"
else
    echo "installed + signed: $APP_PATH"
    echo "LaunchAgent not loaded — run scripts/install-barproto-login-item.sh to start it"
fi
