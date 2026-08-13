#!/usr/bin/env bash
set -euo pipefail

# TCC (the Accessibility permission database) keys the grant to this exact
# signing identity + this exact bundle path. Keep both fixed across rebuilds,
# or you'll have to re-approve barproto in System Settings > Privacy & Security
# > Accessibility every single time. Same reasoning as scripts/bundle.sh (axrecon).
SIGNING_IDENTITY="taskbar-proto-dev"
APP_PATH="$HOME/Applications/barproto.app"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

cd "$ROOT/barproto"
cargo build --release

mkdir -p "$APP_PATH/Contents/MacOS"
cp target/release/barproto "$APP_PATH/Contents/MacOS/barproto"
cp Info.plist "$APP_PATH/Contents/Info.plist"

codesign --force --deep --sign "$SIGNING_IDENTITY" "$APP_PATH"
codesign --verify --verbose "$APP_PATH"

echo "installed + signed: $APP_PATH"
