# Clips

A native GTK4 / libadwaita clip library in Rust. Browse every game clip in your folders, grouped by game,
sorted by date, name, duration, size or game, and play them inline.

- Folders: `~/Videos` and `~/Personal/Videos` by default. Add more with the folder button (Ctrl+,).
  Subfolders are scanned, hardlinks are shown once, and files are never moved or changed.
- Dates come from the file name (SteelSeries, GPU Screen Recorder, NVIDIA and Roblox patterns), else from mtime.
- Games come from the file name (`Game-Name__2024-…`) or from a per-game folder. "Set Game…" overrides it.
- Game icons: `~/.local/share/clips/art/<Game>.png`.
- Library state (favorites, hidden, games, window size): `~/.local/share/clips/library.json`.
  Thumbnails: `~/.cache/clips/thumbs`. Needs `ffmpeg` and `ffprobe` on PATH.

Keys: Ctrl+F search, Ctrl+R rescan, Ctrl+←/→ or PgUp/PgDn previous/next clip, Esc back, Delete trash.

## Build

The desktop (Bazzite) has no GTK headers, so builds run in the `clips-build` distrobox (Fedora 45):

    distrobox enter clips-build -- bash -lc 'cd ~/src/clips && cargo build --release && cargo test --release'
    ./install.sh

Headless screenshot: start `weston --backend=headless --socket=wl-clips` in the box, then run
`WAYLAND_DISPLAY=wl-clips CLIPS_SHOT=out.png [CLIPS_SECTION=Fortnite] [CLIPS_OPEN=0] clips`.
