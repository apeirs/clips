# Clips

A native GTK4 / libadwaita clip library, instant-replay recorder and clip editor for Linux and Windows (x64 and
ARM64), written in Rust.

- **Library**: every game clip in your folders, grouped by game, sorted by date, name, duration, size or game,
  with search, favorites and hiding. Right-click a clip to favorite, edit, copy, hide or delete it. Dates come from file names (SteelSeries, GPU Screen Recorder, NVIDIA, OBS,
  Roblox patterns), else from the file time. Games come from the file name, the folder, or "Set Game…".
- **Instant replay**: keeps the last moments of your screen in memory (any length from 5 s to an hour, any
  frame rate from 10 to 240 fps, a quality preset or your own bitrate; Settings shows the memory it takes) with
  [GPU Screen Recorder](https://git.dec05eba.com/gpu-screen-recorder/about/) and saves it with one key, filed
  under the game that is running. A second key starts and stops a full recording. Shortcuts can be a single key
  (`F9`) or a combination (`Alt+F9`) and work in full-screen games (GNOME custom shortcuts).
- **Separate audio tracks**: game and desktop sound, Discord voice chat, your microphone, and any other app you
  pick are each recorded on their own track, so you can mute them or change their volume later. Every track is
  named after the app it came from ("osu!", "Discord", "Microphone"): new clips from what was playing when you
  saved, other clips from their tags (SteelSeries, Discord, GPU Screen Recorder) and the clip's game.
- **Editor**: split a clip into pieces, trim pieces with handles (cut-off footage stays visible, dimmed, so you
  can drag it back in), delete or reorder them, join other clips onto
  the end (button or drag and drop), and mix the audio tracks with live preview. Undo and redo for every cut.
  Cuts and volumes are saved per clip and are there again next time; the file itself never changes, and Revert
  brings back the original.
- **Export**: MP4 (H.264, HEVC, AV1), WebM (VP9), MKV, MOV, GIF, MP3, M4A or WAV; resolution, frame rate,
  quality or a target file size (two-pass, e.g. 10 MB for Discord), encoding speed, mixed or separate audio
  tracks, audio bitrate, loudness normalization, fades, file name and folder. Each has presets and "Custom" for
  your own value: any height, frame rate, CRF, audio bitrate, loudness target (LUFS) and fade length. Shows the expected size before you
  export and progress while it runs. The NVIDIA encoder is offered when ffmpeg and the driver support it.
- **Drag and drop**: drag a card, the playing video, the "Drag to Share" pill or a finished export straight into Discord,
  a chat or a folder.

- **Updates**: Clips looks for a new release when it opens and installs it (Settings → Library → Updates turns
  that off, or checks now). Windows: the installer runs silently when you close Clips, or right away from
  "Restart". Linux: the new program replaces `~/.local/bin/clips` once it has checked that it runs on your
  system. A portable copy or a system package only says that there is a new version. `clips --update` does the
  same from a terminal.

## Keys

Library: Ctrl+F search, Ctrl+R rescan, Ctrl+, folders. Player: Space or K play/pause, ←/→ 5 s, Ctrl+←/→ or PgUp/PgDn
previous/next clip, E edit, Delete trash, Esc back, F / F11 / double-click full screen (Esc leaves).
Editor: Space or K play/pause, S split at the playhead, Delete remove piece, Alt+←/→ move piece, ←/→ 1 s,
J/L or Shift+←/→ 5 s, Home/End, Ctrl+Z / Ctrl+Shift+Z undo/redo, Ctrl+E export, F / F11 / double-click the
video full screen. Double-click a volume percentage to reset it to 100%. Drag the bar under the video to give
the video or the audio more room (double-click it to fit); the editor remembers the size.

## Windows

Download `Clips-…-windows-x64-setup.exe` (Intel/AMD) or `…-arm64-setup.exe` (Snapdragon) from
[Releases](https://github.com/apeirs/clips/releases), or a portable zip. It installs for your user only (no admin)
and brings everything it needs (GTK, GStreamer, ffmpeg). Windows 10 2004 or newer.

- **Instant replay** runs as a small background process (`clips.exe --recorder`) with an icon in the
  notification area (right-click: save, record, open Clips, stop) and starts when you sign in while it's on. It
  records your main screen with Desktop Duplication and the GPU's H.264 encoder (NVIDIA, Intel, AMD, Qualcomm
  through Media Foundation; x264 when there is none). Sound comes from WASAPI: each app you put on its own track is
  captured by process tree (Windows 10 2004+), the desktop track is everything else, and the microphone is on its
  own. (With several apps apart, the desktop track is a mix of every other program with sound open, since Windows
  can leave only one program out of a loopback capture; Windows' own system sounds aren't in it then.) The shortcuts are global hotkeys; one another app already owns is reported.
- Pick apps for their own track by program name (Discord, Spotify, a game) from what has sound open.
- Track names are stored in an NTFS stream on the clip (`clip.mp4:clips.tracks`).
- Data: `%LOCALAPPDATA%\clips\` (library.json, thumbnails and filmstrips in `cache\`).
- While the screen is locked or a UAC prompt shows, Windows lets nobody capture it; replay resumes by itself.

Build (from an MSYS2 CLANG64 or CLANGARM64 shell's packages, with Rust's `*-pc-windows-gnullvm` target):
see `.github/workflows/build.yml`, which builds both architectures, packs them (`windows/bundle.sh`,
`windows/clips.iss`) and runs `windows/smoke.ps1`, an end-to-end test on a real desktop (screen capture,
hotkeys, recording, per-app audio split, install and uninstall).

## Linux

Download `clips-…-linux-x86_64.tar.gz` from [Releases](https://github.com/apeirs/clips/releases), unpack it and
run `./install.sh` (built on current Fedora; it updates itself from then on). Or build it yourself (below).

## Requirements (Linux)

GTK 4.14+, libadwaita 1.6+, GStreamer (base, good, and a decoder such as gst-libav), `ffmpeg` and `ffprobe` on
PATH. Recording needs the GPU Screen Recorder Flatpak (`com.dec05eba.gpu_screen_recorder`), PipeWire and a
GNOME session (portal capture, custom shortcuts).

## Build

    cargo build --release && cargo test --release
    cargo test --release -- --ignored   # real ffmpeg exports in every format
    ./install.sh                        # ~/.local/bin/clips, desktop file and icon

On immutable systems without GTK headers, build in a toolbox/distrobox with `gtk4-devel`, `libadwaita-devel`,
`gstreamer1-devel` and `gstreamer1-plugins-base-devel`.

## Files (Linux)

- Library state (folders, favorites, hidden, games, recorder and export settings): `~/.local/share/clips/library.json`
- Game icons (optional): `~/.local/share/clips/art/<Game>.png`
- Thumbnails and filmstrips: `~/.cache/clips/`
- Recorder service: `~/.config/systemd/user/clips-replay.service` (written by the app; change settings in the app)
- Audio track names are stored on each recorded clip in the `user.clips.tracks` extended attribute.

## Headless screenshots

Start `weston --backend=headless --socket=wl-clips`, then run with `WAYLAND_DISPLAY=wl-clips CLIPS_SHOT=out.png`
(on Windows just `CLIPS_SHOT`) and optionally `CLIPS_SECTION=<game>`, `CLIPS_OPEN=<n>`, `CLIPS_EDIT=1`, `CLIPS_EXPORT=1`, `CLIPS_EDIT_FILE=<path>`,
`CLIPS_SETTINGS=1`, `CLIPS_SILENT=1` (no sound), `CLIPS_DELAY` / `CLIPS_SHOT_AFTER` (seconds).
`CLIPS_GTK_PLAYER=1` uses GTK's own player on Linux (it plays only the first audio track); `CLIPS_TEST_SCREEN=1` records a test picture instead of
the screen (Windows recorder on a locked or headless machine). For mouse tests, run under `Xvfb` with `GDK_BACKEND=x11` and drive it with `xdotool` (input is handled about
7 s after launch).

## License

MIT
