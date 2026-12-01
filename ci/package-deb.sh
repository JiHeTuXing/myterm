#!/usr/bin/env bash
set -euo pipefail

ARCH="${1:-}"
case "$ARCH" in
  amd64) DEB_ARCH="amd64" ;;
  arm64) DEB_ARCH="arm64" ;;
  *) echo "usage: ci/package-deb.sh amd64|arm64 [glibc-min]" >&2; exit 2 ;;
esac

# The glibc floor has to be the one the binary was actually linked against.
# The manylinux_2_28 build in CI is 2.28; a build made on a Kylin desktop picks
# up that machine's 2.30, and claiming 2.28 there would let dpkg install a
# package that cannot start.
GLIBC_MIN="${2:-2.28}"

VERSION="$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)"
DEB_VERSION="${VERSION}"
BIN="dist/myterm-${ARCH}"
[ -x "$BIN" ] || { echo "missing $BIN; run ci/build-manylinux.sh first" >&2; exit 1; }

PKG_NAME="myterm_${DEB_VERSION}_${DEB_ARCH}"
PKG_ROOT="dist/${PKG_NAME}"
rm -rf "$PKG_ROOT"
mkdir -p "$PKG_ROOT/DEBIAN" \
         "$PKG_ROOT/usr/bin" \
         "$PKG_ROOT/usr/share/applications" \
         "$PKG_ROOT/usr/share/doc/myterm"

install -m 755 "$BIN" "$PKG_ROOT/usr/bin/myterm"
install -m 644 packaging/myterm.desktop "$PKG_ROOT/usr/share/applications/myterm.desktop"

# Every size the hicolor theme asks for, not only the largest.
#
# Installed as one 256px file, the desktop scaled it down itself, and its
# scaler is a box filter: at 16px the chevron and the cursor merged. The
# application draws each size from the master that suits it - including a 16px
# master drawn at 16 - so installing them all is what keeps the menu entry
# sharp.
# `assets/`, not `build/`. The repository ignores `/build` (Rust's own output
# directory), so the renderer that used to live there was never committed and
# every package shipped one 256px file while this branch's `if` never ran.
if [ -f assets/render_icons.py ]; then
  python3 assets/render_icons.py "$PKG_ROOT/usr/share/icons/hicolor"
else
  mkdir -p "$PKG_ROOT/usr/share/icons/hicolor/256x256/apps"
  install -m 644 assets/icon.png "$PKG_ROOT/usr/share/icons/hicolor/256x256/apps/myterm.png"
fi
install -m 644 LICENSE "$PKG_ROOT/usr/share/doc/myterm/LICENSE"
install -m 644 README-build.md "$PKG_ROOT/usr/share/doc/myterm/README.md"
install -m 644 NOTICE "$PKG_ROOT/usr/share/doc/myterm/NOTICE"

INSTALLED_SIZE="$(du -sk "$PKG_ROOT" | cut -f1)"
cat > "$PKG_ROOT/DEBIAN/control" <<EOF
Package: myterm
Version: ${DEB_VERSION}
Architecture: ${DEB_ARCH}
Maintainer: myterm <noreply@example.invalid>
Installed-Size: ${INSTALLED_SIZE}
Depends: libc6 (>= ${GLIBC_MIN}), libgcc-s1 | libgcc1, libx11-6, libxcb1, libxkbcommon0, libxcursor1, libxrandr2, libxi6, libgl1 | libgl1-mesa-glx
Recommends: libegl1 | libegl1-mesa, xdg-desktop-portal, xdg-utils, fonts-dejavu-core, fonts-noto-cjk
Section: net
Priority: optional
Homepage: https://github.com/JiHeTuXing/myterm
Description: Lightweight SSH/SFTP client for Linux
 myterm is a native Rust/egui SSH and SFTP client with tabbed
 terminals, a docked two-pane file browser, and locally encrypted
 session storage. This build targets glibc ${GLIBC_MIN} (Kylin V10).
EOF

# Refresh the desktop's caches, or the new icons are not seen until something
# else rebuilds them.
#
# The panel, the menu and the file manager all read a compiled icon cache and a
# MIME/desktop index; installing new PNGs without touching those leaves the old
# picture on screen - which is exactly what "the taskbar icon did not change"
# was. Both commands are best-effort: a machine without a desktop is still a
# valid place to install a package.
cat > "$PKG_ROOT/DEBIAN/postinst" <<'POSTINST'
#!/bin/sh
set -e
if [ "$1" = "configure" ]; then
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database -q /usr/share/applications >/dev/null 2>&1 || true
    fi
fi
exit 0
POSTINST
chmod 755 "$PKG_ROOT/DEBIAN/postinst"

cat > "$PKG_ROOT/DEBIAN/postrm" <<'POSTRM'
#!/bin/sh
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
    fi
fi
exit 0
POSTRM
chmod 755 "$PKG_ROOT/DEBIAN/postrm"

dpkg-deb --build --root-owner-group "$PKG_ROOT" "dist/${PKG_NAME}.deb"
echo "== ${PKG_NAME}.deb =="
dpkg-deb -I "dist/${PKG_NAME}.deb"
