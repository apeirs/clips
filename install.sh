#!/usr/bin/env bash
# Install the release build for the current user: binary, launcher and icon.
set -euo pipefail
cd "$(dirname "$0")"
install -Dm755 target/release/clips ~/.local/bin/clips
sed "s|^Exec=clips|Exec=$HOME/.local/bin/clips|" data/org.local.Clips.desktop > ~/.local/share/applications/org.local.Clips.desktop
install -Dm644 data/org.local.Clips.svg ~/.local/share/icons/hicolor/scalable/apps/org.local.Clips.svg
update-desktop-database ~/.local/share/applications 2>/dev/null || true
gtk-update-icon-cache -q -t ~/.local/share/icons/hicolor 2>/dev/null || true
echo "installed: ~/.local/bin/clips"
