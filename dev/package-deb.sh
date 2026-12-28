#!/usr/bin/env bash
#
# Builds DBDelve for Linux and wraps it in a Debian/Ubuntu .deb package: the
# binary, the ODBC bridge beside it (where db::plugin::discover() looks), the
# desktop entry, icons and licenses.
#
# DBDELVE_CHANNEL=nightly packages DBDelve Nightly (see dev/linux-channel.sh).
#
# Usage: dev/package-deb.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# shellcheck source=dev/linux-channel.sh
source dev/linux-channel.sh
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64) DEB_ARCH=amd64 ;;
  aarch64 | arm64) DEB_ARCH=arm64 ;;
  *)
    echo "unsupported architecture for .deb: $ARCH" >&2
    exit 1
    ;;
esac

DEB_VERSION="${VERSION//-/\~}"
NAME="$SLUG-$VERSION-linux-$DEB_ARCH"
STAGE="$TARGET_DIR/linux/$NAME.deb-root"
DEB="$TARGET_DIR/linux/$NAME.deb"

cargo build --release
dev/plugins.sh --release
dev/check-linux-floor.sh "$TARGET_DIR/release/dbdelve" "$TARGET_DIR"/release/plugins/odbc/bin/*

rm -rf "$STAGE" "$DEB"
mkdir -p \
  "$STAGE/DEBIAN" \
  "$STAGE/usr/bin" \
  "$STAGE/usr/lib/$SLUG/plugins" \
  "$STAGE/usr/share/applications" \
  "$STAGE/usr/share/doc/$SLUG/licenses"

# Install under /usr/lib/<slug>/ so plugins/ sits beside the resolved
# executable (db::plugin::discover()) without putting a directory in /usr/bin.
install -m 755 "$TARGET_DIR/release/dbdelve" "$STAGE/usr/lib/$SLUG/$SLUG"
cp -R "$TARGET_DIR/release/plugins/odbc" "$STAGE/usr/lib/$SLUG/plugins/odbc"
ln -s "../lib/$SLUG/$SLUG" "$STAGE/usr/bin/$SLUG"

desktop_entry > "$STAGE/usr/share/applications/$SLUG.desktop"
chmod 644 "$STAGE/usr/share/applications/$SLUG.desktop"
for SIZE in "${ICON_SIZES[@]}"; do
  install -Dm 644 "assets/linux/icons/$SLUG-$SIZE.png" \
    "$STAGE/usr/share/icons/hicolor/${SIZE}x${SIZE}/apps/$SLUG.png"
done

cp LICENSE NOTICES.md "$STAGE/usr/share/doc/$SLUG/"
cp -R licenses/* "$STAGE/usr/share/doc/$SLUG/licenses/"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: $SLUG
Version: $DEB_VERSION
Section: database
Priority: optional
Architecture: $DEB_ARCH
Maintainer: DBDelve <https://github.com/akmalazahwa/dbdelve>
Depends: libc6 (>= 2.35), libstdc++6 (>= 12), libgcc-s1, libxkbcommon0, libxkbcommon-x11-0, libxcb1, libxcb-xkb1
Recommends: unixodbc
Description: A fast, native, multi-engine database client
 Native database client built on GPUI supporting PostgreSQL, MySQL, MariaDB,
 SQLite, DuckDB, Snowflake, SQL Server, MongoDB, Redis, ClickHouse, and ODBC.
EOF
chmod 644 "$STAGE/DEBIAN/control"

dpkg-deb --root-owner-group --build "$STAGE" "$DEB"
rm -rf "$STAGE"

SHA="$(sha256sum "$DEB" | cut -d' ' -f1)"
echo "built $DEB (v$VERSION)"
echo "sha256 $SHA"
