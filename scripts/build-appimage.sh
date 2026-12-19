#!/usr/bin/env bash
set -euo pipefail
trap 'echo "AppImage build failed at line $LINENO" >&2' ERR
cd "$(dirname "$0")/.."

if [[ $(uname -m) != x86_64 || $(id -u) == 0 ]]; then
  echo 'Build as a regular user in the x86_64 Debian 13 build environment.' >&2
  exit 1
fi
binary=$(realpath "${1:-target/release/the-cursed-moon-store}")
version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')
test "$("$binary" --version)" = "The Cursed Moon Store $version"
mkdir -p dist
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
appdir="$work/AppDir"
mkdir -p "$appdir/usr/lib/gio/modules" "$appdir/usr/lib/gtk-4.0"

# Pin every executable download, including the runtime embedded in the output.
download() {
  curl --fail --location --retry 3 "$1" --output "$work/$2"
  printf '%s  %s\n' "$3" "$work/$2" | sha256sum --check -
  chmod +x "$work/$2"
}
download https://github.com/linuxdeploy/linuxdeploy/releases/download/1-alpha-20251107-1/linuxdeploy-x86_64.AppImage linuxdeploy.AppImage c20cd71e3a4e3b80c3483cef793cda3f4e990aca14014d23c544ca3ce1270b4d
download https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage appimagetool.AppImage ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
download https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64 runtime-x86_64 2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
export APPIMAGE_EXTRACT_AND_RUN=1

# Dynamic modules are not visible in the executable's ELF dependencies.
libdir=$(pkg-config --variable=libdir glib-2.0)
pixbufdir=$(pkg-config --variable=gdk_pixbuf_moduledir gdk-pixbuf-2.0)
query_loaders=$(pkg-config --variable=gdk_pixbuf_query_loaders gdk-pixbuf-2.0)
gio_query=$(pkg-config --variable=gio_querymodules gio-2.0)
test -n "$libdir"
test -n "$pixbufdir"
query_loaders=${query_loaders:-$libdir/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders}
libraries=()
shopt -s nullglob
pixbuf_modules=("$pixbufdir"/*.so)
# Modern Arch uses Glycin and may ship no legacy GdkPixbuf modules.
# Bundle optional modules when present; an empty directory is valid.
for module in "${pixbuf_modules[@]}" "$libdir"/gio/modules/*.so; do
  libraries+=(--library "$module")
done
# Use the distribution's patchelf and strip the Rust executable before bundling.
NO_STRIP=1 PATCHELF=/usr/bin/patchelf "$work/linuxdeploy.AppImage" --appdir "$appdir" \
  --executable "$binary" \
  --desktop-file data/com.cursedmoon.Store.desktop \
  --icon-file data/icons/hicolor/scalable/apps/com.cursedmoon.Store.svg \
  --custom-apprun packaging/appimage/AppRun "${libraries[@]}"

# linuxdeploy places module libraries alongside their dependencies in usr/lib.
# Relative loader names resolve through AppRun's library path after relocation.
: > "$appdir/usr/lib/loaders.cache"
if (( ${#pixbuf_modules[@]} > 0 )); then
  "$query_loaders" "${pixbuf_modules[@]}" | \
    sed "s|$pixbufdir/||g" > "$appdir/usr/lib/loaders.cache"
fi
for module in "$libdir"/gio/modules/*.so; do
  ln -s "../../$(basename "$module")" "$appdir/usr/lib/gio/modules/$(basename "$module")"
done
"${gio_query:-gio-querymodules}" "$appdir/usr/lib/gio/modules"

mkdir -p "$appdir/usr/share/glib-2.0" "$appdir/usr/share/icons/hicolor"
cp -a /usr/share/glib-2.0/schemas "$appdir/usr/share/glib-2.0/"
glib-compile-schemas "$appdir/usr/share/glib-2.0/schemas"
cp -a /usr/share/icons/Adwaita "$appdir/usr/share/icons/"
cp /usr/share/icons/hicolor/index.theme "$appdir/usr/share/icons/hicolor/"
install -Dm644 packaging/appimage/environment.keys "$appdir/usr/share/the-cursed-moon-store/environment.keys"
install -Dm644 data/com.cursedmoon.Store.metainfo.xml "$appdir/usr/share/metainfo/com.cursedmoon.Store.metainfo.xml"
install -Dm644 LICENSE "$appdir/usr/share/licenses/the-cursed-moon-store/LICENSE"
# Preserve dependency notices and exact versions for release provenance.
if command -v dpkg-query >/dev/null; then
  mkdir -p "$appdir/usr/share/doc"
  (cd /usr/share/doc && cp -L --parents -- */copyright "$appdir/usr/share/doc/")
  cp -a /usr/share/common-licenses "$appdir/usr/share/"
  dpkg-query -W > "$appdir/usr/share/the-cursed-moon-store/build-packages.txt"
else
  cp -a /usr/share/licenses/. "$appdir/usr/share/licenses/"
  pacman -Q > "$appdir/usr/share/the-cursed-moon-store/build-packages.txt"
fi
cp /etc/os-release "$appdir/usr/share/the-cursed-moon-store/build-os-release"
getconf GNU_LIBC_VERSION > "$appdir/usr/share/the-cursed-moon-store/glibc-baseline.txt"

ARCH=x86_64 "$work/appimagetool.AppImage" --no-appstream \
  --runtime-file "$work/runtime-x86_64" "$appdir" \
  "dist/the-cursed-moon-store-$version-x86_64.AppImage"
