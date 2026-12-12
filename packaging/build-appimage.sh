#!/usr/bin/env bash
# Build DB Deck as an AppImage: target/appimage/DB_Deck-<version>-<arch>.AppImage
#
# Uses linuxdeploy + linuxdeploy-plugin-gtk (downloaded once into
# target/appimage/tools) to bundle GTK 4, libadwaita and GtkSourceView.
# The AppImage runs on distros whose glibc is at least as new as the build host's.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/target/appimage"
TOOLS="$OUT/tools"
APPDIR="$OUT/AppDir"
ARCH="$(uname -m)"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n1)"

mkdir -p "$TOOLS"
fetch() { # url dest
    [ -x "$2" ] || { curl -fL --retry 3 -o "$2.part" "$1" && mv "$2.part" "$2" && chmod +x "$2"; }
}
fetch "https://github.com/linuxdeploy/linuxdeploy/releases/download/continuous/linuxdeploy-$ARCH.AppImage" \
      "$TOOLS/linuxdeploy-$ARCH.AppImage"
fetch "https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gtk/master/linuxdeploy-plugin-gtk.sh" \
      "$TOOLS/linuxdeploy-plugin-gtk.sh"

cargo build --release --manifest-path "$ROOT/Cargo.toml"

rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/share/applications" "$APPDIR/usr/share/icons/hicolor/scalable/apps"
install -Dm755 "$ROOT/target/release/dbdeck" "$APPDIR/usr/bin/dbdeck"
sed 's/^Icon=.*/Icon=dbdeck/' "$ROOT/packaging/dev.local.DbDeck.desktop" \
    > "$APPDIR/usr/share/applications/dbdeck.desktop"
cp "$ROOT/packaging/dbdeck.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/dbdeck.svg"

# Syntax definitions and style schemes for the query editor.
if [ -d /usr/share/gtksourceview-5 ]; then
    cp -r /usr/share/gtksourceview-5 "$APPDIR/usr/share/"
fi

export PATH="$TOOLS:$PATH"
export DEPLOY_GTK_VERSION=4
export NO_STRIP=1   # bundled linuxdeploy strip is too old for newer ELF sections
export APPIMAGE_EXTRACT_AND_RUN=1  # works without FUSE
export LINUXDEPLOY_OUTPUT_VERSION="$VERSION"

cd "$OUT"
"$TOOLS/linuxdeploy-$ARCH.AppImage" \
    --appdir "$APPDIR" \
    --plugin gtk \
    --desktop-file "$APPDIR/usr/share/applications/dbdeck.desktop" \
    --icon-file "$APPDIR/usr/share/icons/hicolor/scalable/apps/dbdeck.svg" \
    --output appimage

ls -lh "$OUT"/*.AppImage
