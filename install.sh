#!/usr/bin/env bash
# Install Clips for the current user: binary, launcher and icon. Works from the source tree (after
# cargo build --release) and from an unpacked release archive (clips next to this script).
set -euo pipefail
cd "$(dirname "$0")"
bin=target/release/clips
[ -f clips ] && bin=clips
install -Dm755 "$bin" ~/.local/bin/clips
sed "s|^Exec=clips|Exec=$HOME/.local/bin/clips|" data/org.local.Clips.desktop > ~/.local/share/applications/org.local.Clips.desktop
install -Dm644 data/org.local.Clips.svg ~/.local/share/icons/hicolor/scalable/apps/org.local.Clips.svg
update-desktop-database ~/.local/share/applications 2>/dev/null || true
gtk-update-icon-cache -q -t ~/.local/share/icons/hicolor 2>/dev/null || true
echo "installed: ~/.local/bin/clips"
