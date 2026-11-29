#!/bin/sh
# Builds Reflux-<version>-<arch>.AppImage from a release build, with GStreamer and its plugins
# bundled (linuxdeploy + linuxdeploy-plugin-gstreamer). `fonts/` sits beside the executable
# (`theme::font_dir`). Usage: packaging/linux/appimage.sh <version>
set -eu
cd "$(git rev-parse --show-toplevel)"
version=$1
arch=$(uname -m)
tools=$(mktemp -d)
app=$(mktemp -d)/AppDir
trap 'rm -rf "$tools"' EXIT
curl -fsSL -o "$tools/linuxdeploy" "https://github.com/linuxdeploy/linuxdeploy/releases/download/continuous/linuxdeploy-$arch.AppImage"
curl -fsSL -o "$tools/linuxdeploy-plugin-gstreamer.sh" https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gstreamer/master/linuxdeploy-plugin-gstreamer.sh
chmod +x "$tools"/*
mkdir -p "$app/usr/bin"
cp -R assets/fonts "$app/usr/bin/fonts"
cp assets/media/images/app-icon.png "$tools/reflux.png"
export PATH="$tools:$PATH" APPIMAGE_EXTRACT_AND_RUN=1 LDAI_OUTPUT="$PWD/Reflux-$version-$arch.AppImage"
# The PipeWire plugin (screen/app audio, cameras) uses the host's libpipewire: a bundled one looks
# for its modules and SPA plugins at the build distribution's paths. WebKitGTK 4.1 likewise
# hardcodes distro-specific paths for its helper binaries (WebKitWebProcess, WebKitNetworkProcess),
# so bundling libwebkit2gtk-4.1 / libjavascriptcoregtk-4.1 / libgtk-3 / libgdk-3 without matching
# helpers breaks across distros. The env reaches the plugin's own linuxdeploy run too.
export LINUXDEPLOY_EXCLUDED_LIBRARIES='libpipewire-0.3.so*;libwebkit2gtk-4.1.so*;libjavascriptcoregtk-4.1.so*;libgtk-3.so*;libgdk-3.so*'
test -f "$(pkg-config --variable=pluginsdir gstreamer-1.0)/libgstpipewire.so"
export GSTREAMER_PLUGINS_DIR="${GSTREAMER_PLUGINS_DIR:-$(pkg-config --variable=pluginsdir gstreamer-1.0)}"
export GSTREAMER_HELPERS_DIR="${GSTREAMER_HELPERS_DIR:-$(pkg-config --variable=pluginscannerdir gstreamer-1.0)}"
linuxdeploy --appdir "$app" --executable target/release/reflux --desktop-file packaging/reflux.desktop --icon-file "$tools/reflux.png" --plugin gstreamer
# GIO's TLS module, built against the bundled glib and gnutls: without it libsoup can't fetch
# https and attachment videos fall back to curlhttpsrc, which stalls after a seek.
mkdir -p "$app/usr/lib/gio/modules"
cp "$(pkg-config --variable=giomoduledir gio-2.0)/libgiognutls.so" "$app/usr/lib/gio/modules/"
test -f "$app/usr/lib/libgnutls.so.30"
# The plugin's hook ends in `[ -n "$GST_PTP_HELPER" ] && export ...`, which fails without that
# helper, and AppRun sources hooks under `set -e`: the AppImage exited 1 before starting.
echo true >> "$app/apprun-hooks/linuxdeploy-plugin-gstreamer.sh"
# The mount path changes every launch, so GStreamer rescans the bundled plugins each time: do it
# in-process (no gst-plugin-scanner is bundled; each plugin's failed fork cost ~2 s overall; the
# hook's REUSE_PLUGIN_SCANNER=no forces the fork even with FORK=no), into a registry of our own
# rather than invalidating the system one.
cat >> "$app/apprun-hooks/linuxdeploy-plugin-gstreamer.sh" <<'EOF'
unset GST_REGISTRY_REUSE_PLUGIN_SCANNER
export GST_REGISTRY_FORK=no
export GST_REGISTRY="${XDG_CACHE_HOME:-$HOME/.cache}/reflux/gstreamer-registry.bin"
# Only the bundled GIO modules: the host's are built against its own glib.
export GIO_MODULE_DIR="${APPDIR}/usr/lib/gio/modules"
EOF
linuxdeploy --appdir "$app" --output appimage
