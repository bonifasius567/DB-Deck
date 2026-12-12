#! /usr/bin/env bash
# AppRun hook for the bundled GTK 4 / libadwaita (replaces linuxdeploy-plugin-gtk's).
#
# It sets only the paths of the bundle. Unlike the plugin's own hook it does not
# set GTK_THEME, which makes libadwaita step aside for GTK's built-in Adwaita and
# breaks themes in ~/.config/gtk-4.0/gtk.css, and it does not force
# GDK_BACKEND=x11, so the app runs natively on Wayland.
# Set APPIMAGE_GTK_THEME or GDK_BACKEND yourself to override either.

export APPDIR="${APPDIR:-"$(dirname "$(realpath "$0")")"}" # Workaround to run extracted AppImage
if [ -n "${APPIMAGE_GTK_THEME:-}" ]; then
    export GTK_THEME="$APPIMAGE_GTK_THEME"
fi
export GTK_DATA_PREFIX="$APPDIR"
export XDG_DATA_DIRS="$APPDIR/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
export GSETTINGS_SCHEMA_DIR="$APPDIR/usr/share/glib-2.0/schemas"
export GI_TYPELIB_PATH="$APPDIR/usr/lib/girepository-1.0"
export GTK_EXE_PREFIX="$APPDIR/usr"
export GTK_PATH="$APPDIR/usr/lib/gtk-4.0"
export GDK_PIXBUF_MODULE_FILE="$APPDIR/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"
