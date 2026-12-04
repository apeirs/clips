#!/usr/bin/env bash
# Collect a self-contained Clips for Windows from an MSYS2 CLANGARM64 or CLANG64 shell:
#   windows/bundle.sh <path to clips.exe> <output dir>
# Layout: bin/ (clips.exe, ffmpeg, ffprobe, gdbus and every DLL they need), lib/ (GStreamer plugins,
# image loaders), share/ (icons, GSettings schemas), libexec/ (GStreamer's plugin scanner).
set -euo pipefail
exe=$(cygpath -u "$1"); out=$(cygpath -u "$2")
prefix=$(cygpath -u "$MINGW_PREFIX")
here=$(cd "$(dirname "$0")" && pwd)
rm -rf "$out"; mkdir -p "$out/bin" "$out/lib/gstreamer-1.0" "$out/libexec/gstreamer-1.0" "$out/share/glib-2.0/schemas" "$out/share/icons"

# GStreamer plugins Clips uses: capture (d3d11, wasapi2), encoders (nvcodec, qsv, amf, mediafoundation,
# x264, openh264), MP4/AAC, decoding and playback.
plugins="coreelements app playback typefindfunctions isomp4 audioconvert audioresample audiorate audiomixer volume
  autodetect videoconvertscale videorate videotestsrc audiotestsrc d3d11 d3d12 dxgi wasapi2 mediafoundation
  nvcodec qsv amfcodec libav videoparsersbad audioparsers x264 openh264 opus aom dav1d vpx matroska
  wavparse wavenc level"
for p in $plugins; do
  f="$prefix/lib/gstreamer-1.0/libgst$p.dll"
  [ -f "$f" ] && cp "$f" "$out/lib/gstreamer-1.0/" || echo "note: no plugin $p"
done
cp "$prefix/libexec/gstreamer-1.0/gst-plugin-scanner.exe" "$out/libexec/gstreamer-1.0/"

cp "$exe" "$out/bin/clips.exe"
for t in ffmpeg ffprobe gdbus gspawn-win64-helper gspawn-win64-helper-console; do
  [ -f "$prefix/bin/$t.exe" ] && cp "$prefix/bin/$t.exe" "$out/bin/"
done

# Image loaders (SVG for icons) and their cache, with paths relative to the install.
pixdir=$(ls -d "$prefix"/lib/gdk-pixbuf-2.0/2.10.0)
mkdir -p "$out/lib/gdk-pixbuf-2.0/2.10.0/loaders"
cp "$pixdir"/loaders/*.dll "$out/lib/gdk-pixbuf-2.0/2.10.0/loaders/"
sed "s|$(cygpath -m "$prefix")/||g; s|$(cygpath -w "$prefix" | sed 's/\\/\\\\\\\\/g')\\\\\\\\||g" "$pixdir/loaders.cache" > "$out/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"

# Every DLL that anything above needs, from the MSYS2 prefix only (Windows' own DLLs stay out).
win_prefix=$(cygpath -m "$prefix" | tr 'A-Z' 'a-z')
deps() { ntldd -R "$@" 2>/dev/null | tr -d '\r' | awk '{print $3}' | sed 's|\\|/|g' | while read -r d; do
  [[ "$(echo "$d" | tr 'A-Z' 'a-z')" == "$win_prefix"/bin/* ]] && echo "$d"; done | sort -u; }
mapfile -t all < <(deps "$out"/bin/*.exe "$out"/lib/gstreamer-1.0/*.dll "$out"/lib/gdk-pixbuf-2.0/2.10.0/loaders/*.dll "$out"/libexec/gstreamer-1.0/*.exe)
for d in "${all[@]}"; do cp -n "$(cygpath -u "$d")" "$out/bin/"; done

# GSettings schemas GTK needs (file chooser, color chooser and the like).
cp "$prefix"/share/glib-2.0/schemas/org.gtk.gtk4.*.gschema.xml "$out/share/glib-2.0/schemas/"
glib-compile-schemas "$out/share/glib-2.0/schemas"

# Icons: Adwaita (symbolic) and hicolor with the app's own icon.
cp -r "$prefix/share/icons/Adwaita" "$out/share/icons/"
mkdir -p "$out/share/icons/hicolor/scalable/apps"
cp "$prefix/share/icons/hicolor/index.theme" "$out/share/icons/hicolor/"
cp "$here/../data/org.local.Clips.svg" "$out/share/icons/hicolor/scalable/apps/"
gtk4-update-icon-cache -q -t -f "$out/share/icons/Adwaita" || true
gtk4-update-icon-cache -q -t -f "$out/share/icons/hicolor" || true

cp "$here/../LICENSE" "$out/LICENSE.txt"
echo "bundle: $out ($(du -sh "$out" | cut -f1), $(ls "$out/bin" | wc -l) files in bin)"
