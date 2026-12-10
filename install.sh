#!/bin/sh
# Build Grabadora and install it for the current user.
set -eu
cd "$(dirname "$0")"
cargo build --release
install -Dm 0755 target/release/grabadora "$HOME/.local/bin/grabadora"
install -Dm 0644 data/io.github.fnll.Grabadora.desktop "$HOME/.local/share/applications/io.github.fnll.Grabadora.desktop"
install -Dm 0644 data/io.github.fnll.Grabadora.svg "$HOME/.local/share/icons/hicolor/scalable/apps/io.github.fnll.Grabadora.svg"
echo "Installed ~/.local/bin/grabadora"
