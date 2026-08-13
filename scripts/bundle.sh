#!/usr/bin/env bash
set -euo pipefail

# TCC (the Accessibility permission database) keys the grant to this exact
# signing identity + this exact launch path. Keep both fixed across rebuilds,
# or you'll have to re-approve axrecon in System Settings > Privacy & Security
# > Accessibility every single time.
SIGNING_IDENTITY="taskbar-proto-dev"
INSTALL_PATH="$HOME/bin/axrecon"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

cd "$ROOT/axrecon"
cargo build --release

mkdir -p "$(dirname "$INSTALL_PATH")"
cp target/release/axrecon "$INSTALL_PATH"

codesign --force --sign "$SIGNING_IDENTITY" "$INSTALL_PATH"
codesign --verify --verbose "$INSTALL_PATH"

echo "installed + signed: $INSTALL_PATH"
