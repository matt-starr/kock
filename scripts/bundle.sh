#!/usr/bin/env bash
set -euo pipefail

# Signs ad-hoc ("-") by default, so anyone can build without a certificate. The catch:
# TCC (the Accessibility permission database) keys the grant to the code signature, and an
# ad-hoc signature changes with every build, so you'd have to re-approve kock in System
# Settings > Privacy & Security > Accessibility after every rebuild. To avoid that, create a
# self-signed code-signing certificate in Keychain Access (Certificate Assistant > Create a
# Certificate, type "Code Signing") and pass its name:
#
#     KOCK_SIGNING_IDENTITY="my-kock-cert" scripts/bundle.sh
#
# Keep that identity and the bundle path below fixed across rebuilds and the grant sticks.
SIGNING_IDENTITY="${KOCK_SIGNING_IDENTITY:--}"
APP_PATH="$HOME/Applications/kock.app"
SERVICE="gui/$(id -u)/com.starryware.kock"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

cd "$ROOT"
# Keep in step with LSMinimumSystemVersion in Info.plist. 14.0 is the floor because the
# window previews use ScreenCaptureKit's SCScreenshotManager, which arrived in macOS 14.
export MACOSX_DEPLOYMENT_TARGET=14.0
cargo build --release

# Build AppIcon.icns from kock-app.png, a black copy of kock.png (the white Applications
# menu button icon). White suits the dark bar but disappears against Finder's and
# Launchpad's light backgrounds. Both PNGs are cropped tight to their artwork, but macOS's
# icon grid expects the artwork at roughly 824/1024 of the canvas with transparent margin
# around it (the same reason main.rs draws the menu icon at APPS_ICON_SIZE rather than the
# full button frame), so it's padded out first or Finder would draw it noticeably bigger
# than every other icon.
ICON_WORK="$(mktemp -d)"
trap 'rm -rf "$ICON_WORK"' EXIT
sips -Z 824 kock-app.png --out "$ICON_WORK/art.png" >/dev/null
sips -p 1024 1024 "$ICON_WORK/art.png" --out "$ICON_WORK/master.png" >/dev/null
ICONSET="$ICON_WORK/AppIcon.iconset"
mkdir "$ICONSET"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$ICON_WORK/master.png" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" "$ICON_WORK/master.png" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$ICON_WORK/AppIcon.icns"

# Stop the running bar *before* touching the bundle. Rewriting Contents/MacOS/kock while
# the old process still has those pages mapped invalidates their signature — the kernel
# kills it, and the stale cdhash it caches for that path takes the *next* launch down too.
# That shows up as `last exit reason = OS_REASON_CODESIGNING` in `launchctl print`, and the
# bar just silently never comes back. The plist has no KeepAlive, so nothing restarts it
# until the kickstart at the end of this script.
if launchctl print "$SERVICE" >/dev/null 2>&1; then
    launchctl kill SIGTERM "$SERVICE" 2>/dev/null || true
    # SIGTERM isn't instant, and writing while it's still winding down is the very thing
    # above. Bounded so a wedged process can't hang the script forever.
    for _ in $(seq 20); do
        pgrep -qf "$APP_PATH/Contents/MacOS/kock" || break
        sleep 0.1
    done
fi

mkdir -p "$APP_PATH/Contents/MacOS" "$APP_PATH/Contents/Resources"
# rm before cp so the binary lands as a fresh inode instead of being overwritten in place —
# same cached-cdhash problem as above, for the case where the old process hadn't fully gone.
rm -f "$APP_PATH/Contents/MacOS/kock"
cp target/release/kock "$APP_PATH/Contents/MacOS/kock"
cp Info.plist "$APP_PATH/Contents/Info.plist"
cp "$ICON_WORK/AppIcon.icns" "$APP_PATH/Contents/Resources/AppIcon.icns"

codesign --force --deep --sign "$SIGNING_IDENTITY" "$APP_PATH"
codesign --verify --verbose "$APP_PATH"

# Finder and Launchpad cache icons per bundle; touching the bundle makes them notice the
# new one without a logout.
touch "$APP_PATH"

# Only when the agent is actually loaded — a first-time install has no service to start
# yet, and that's what install-login-item.sh is for.
if launchctl print "$SERVICE" >/dev/null 2>&1; then
    # The first launch straight after re-signing sometimes gets SIGKILLed with a "Launch
    # Constraint Violation" (namespace CODESIGNING in the crash report), while the same binary
    # a moment later starts fine. So wait a few seconds to see it stay up, and retry if not.
    for attempt in 1 2 3; do
        launchctl kickstart -k "$SERVICE"
        sleep 3
        # Captured first rather than piped: under pipefail, `grep -q` quitting early can
        # SIGPIPE launchctl and fail the check even when kock is running.
        status="$(launchctl print "$SERVICE")"
        if grep -q "^[[:space:]]*state = running" <<<"$status"; then
            break
        fi
        if [ "$attempt" -eq 3 ]; then
            echo "kock failed to stay running after $attempt attempts — see \`launchctl print $SERVICE\`" >&2
            exit 1
        fi
        echo "kock didn't stay running (attempt $attempt), retrying..." >&2
    done
    echo "installed + signed + restarted: $APP_PATH"
else
    echo "installed + signed: $APP_PATH"
    echo "LaunchAgent not loaded — run scripts/install-login-item.sh to start it"
fi
