#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
# Other source builds continue to use the system playback tools.
if [[ "$(uname -m)" == x86_64 ]]; then
  MOUSA_PLAYBACK_BUNDLE="$(bash scripts/playback-bundle.sh)"
  export MOUSA_PLAYBACK_BUNDLE
fi
cargo build --release --locked
install -Dm755 target/release/mousa "$HOME/.local/bin/mousa"
install -Dm755 target/release/mousa-mcp "$HOME/.local/bin/mousa-mcp"
install -Dm755 target/release/mousa-launcher "$HOME/.local/bin/mousa-launcher"
"$HOME/.local/bin/mousa-launcher" --register
install -Dm644 assets/mousa.desktop "$HOME/.local/share/applications/mousa.desktop"
install -Dm644 assets/mousa.svg "$HOME/.local/share/icons/hicolor/scalable/apps/mousa.svg"
if command -v update-desktop-database >/dev/null; then
  update-desktop-database "$HOME/.local/share/applications"
fi
printf 'Installed Mousa. Launch it from your applications menu.\n'
