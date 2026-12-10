#!/bin/sh
# Build Estrimer Mini and install it for the current user.
set -eu
cd "$(dirname "$0")"
cargo build --release
install -Dm 0755 target/release/estrimer-mini "$HOME/.local/bin/estrimer-mini"
install -Dm 0644 data/io.github.fnll.EstrimerMini.desktop "$HOME/.local/share/applications/io.github.fnll.EstrimerMini.desktop"
install -Dm 0644 data/io.github.fnll.EstrimerMini.svg "$HOME/.local/share/icons/hicolor/scalable/apps/io.github.fnll.EstrimerMini.svg"
echo "Installed ~/.local/bin/estrimer-mini"
