#!/usr/bin/env bash
# Build dist/retypr_<version>_<arch>.deb from target/release/Retypr.
# Usage: packaging/linux/build-deb.sh [--skip-build]
set -euo pipefail
umask 022
cd "$(dirname "$0")/../.."

SKIP_BUILD=0
for a in "$@"; do
  case "$a" in
    --skip-build) SKIP_BUILD=1 ;;
    *) echo "unknown option: $a" >&2; exit 2 ;;
  esac
done

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
ARCH=$(dpkg --print-architecture)
PKG_DIR="packaging/linux"

if [ "$SKIP_BUILD" != 1 ]; then
  cargo build --release
fi
[ -x target/release/Retypr ] || { echo "missing target/release/Retypr" >&2; exit 1; }

ROOT=$(mktemp -d)
chmod 755 "$ROOT"
trap 'rm -rf "$ROOT"' EXIT

# The real binary lives in /usr/lib/retypr so data/sounds next to it can seed the user folder.
install -Dm755 target/release/Retypr "$ROOT/usr/lib/retypr/Retypr"
mkdir -p "$ROOT/usr/bin"
ln -s ../lib/retypr/Retypr "$ROOT/usr/bin/retypr"
install -Dm644 assets/sounds/manual-switch.mp3 "$ROOT/usr/lib/retypr/data/sounds/manual-switch.mp3"
install -Dm644 assets/sounds/automatic-correction.mp3 "$ROOT/usr/lib/retypr/data/sounds/automatic-correction.mp3"
install -Dm644 "$PKG_DIR/70-retypr.rules" "$ROOT/usr/lib/udev/rules.d/70-retypr.rules"
install -Dm644 "$PKG_DIR/retypr.desktop" "$ROOT/usr/share/applications/retypr.desktop"
install -Dm644 assets/retypr-1024.png "$ROOT/usr/share/icons/hicolor/1024x1024/apps/retypr.png"
for n in 16 24 32 48 64 128 256 512; do
  install -Dm644 "assets/icons/retypr-$n.png" "$ROOT/usr/share/icons/hicolor/${n}x${n}/apps/retypr.png"
done
install -Dm644 README.md "$ROOT/usr/share/doc/retypr/README.md"
install -Dm644 "$PKG_DIR/copyright" "$ROOT/usr/share/doc/retypr/copyright"
install -Dm755 "$PKG_DIR/postinst" "$ROOT/DEBIAN/postinst"
install -Dm755 "$PKG_DIR/postrm" "$ROOT/DEBIAN/postrm"

INSTALLED_SIZE=$(du -sk "$ROOT/usr" | cut -f1)
cat > "$ROOT/DEBIAN/control" <<CONTROL
Package: retypr
Version: $VERSION
Section: utils
Priority: optional
Architecture: $ARCH
Installed-Size: $INSTALLED_SIZE
Depends: libc6, libgcc-s1, libasound2t64 | libasound2, libx11-6, libxdo3, libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, libwayland-cursor0, libwayland-egl1, libegl1, libgl1, libglx0, libgles2, udev
Maintainer: DimmOFF <https://github.com/DimmOFF/Retypr>
Homepage: https://github.com/DimmOFF/Retypr
Description: Automatic keyboard layout switcher and typo corrector
 Retypr detects words typed in the wrong keyboard layout and replaces
 them with the corrected text while switching the layout. On Linux it
 reads keyboards directly from /dev/input (evdev), switches layouts via
 the COSMIC Wayland protocol or X11 XKB, and simulates input via Wayland
 virtual keyboard or X11.
CONTROL

mkdir -p dist
OUT="dist/retypr_${VERSION}_${ARCH}.deb"
dpkg-deb --root-owner-group --build "$ROOT" "$OUT"
echo "Built $OUT"
