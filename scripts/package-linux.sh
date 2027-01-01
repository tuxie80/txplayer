#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VER="$(awk -F '"' '/^version = / { print $2; exit }' "$ROOT/Cargo.toml")"
OUT="$ROOT/target/linux"
BIN="$ROOT/target/release/txplayer"

cd "$ROOT"
if [[ "${1:-}" != "--skip-build" ]]; then
    cargo build --release
fi

rm -rf "$OUT"
mkdir -p "$OUT/portable"

# 1. Debian / Ubuntu .deb package (built when dpkg-deb is available)
if command -v dpkg-deb >/dev/null 2>&1; then
    mkdir -p "$OUT/deb/DEBIAN" \
             "$OUT/deb/usr/bin" \
             "$OUT/deb/usr/share/applications" \
             "$OUT/deb/usr/share/icons/hicolor/256x256/apps" \
             "$OUT/deb/usr/share/icons/hicolor/scalable/apps" \
             "$OUT/deb/usr/share/doc/txplayer"

    cp "$BIN" "$OUT/deb/usr/bin/txplayer"
    chmod 0755 "$OUT/deb/usr/bin/txplayer"
    cp "$ROOT/packaging/linux/txplayer.desktop" "$OUT/deb/usr/share/applications/txplayer.desktop"
    cp "$ROOT/assets/AppIcon.png" "$OUT/deb/usr/share/icons/hicolor/256x256/apps/txplayer.png"
    cp "$ROOT/assets/AppIcon.svg" "$OUT/deb/usr/share/icons/hicolor/scalable/apps/txplayer.svg"
    cp "$ROOT/LICENSE" "$OUT/deb/usr/share/doc/txplayer/copyright"

    ARCH="$(dpkg --print-architecture 2>/dev/null || echo amd64)"
    INSTALLED_KB="$(du -sk "$OUT/deb/usr" | awk '{print $1}')"
    cat > "$OUT/deb/DEBIAN/control" <<EOF
Package: txplayer
Version: ${VER}
Section: sound
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_KB}
Depends: libasound2t64 | libasound2, libgtk-3-0t64 | libgtk-3-0, libssl3t64 | libssl3, libgl1 | libegl1, libxkbcommon0
Maintainer: Tuxie <tuxie@tuxie.eu>
Homepage: https://tuxie.eu/txplayer/
Description: Native Rust audiophile music player, 88-key visualizer & master library
 TxPlayer is a 100% free, native Rust music player featuring Bit-Perfect DAC
 output, native DoP v1.1 DSD64-512 & SACD ISO playback, 64-bit DSP with
 interactive EQ & FFT convolution, 88-key Piano & Grand Staff visualizers,
 Blind ABX Lab, and an offline master library database.
EOF

    dpkg-deb --root-owner-group --build "$OUT/deb" "$OUT/txplayer_${VER}_${ARCH}.deb"
    printf '%s\n' "$OUT/txplayer_${VER}_${ARCH}.deb"
else
    echo "Note: dpkg-deb not found; skipping .deb build and creating portable .tar.gz." >&2
fi

# 2. Universal Linux portable .tar.gz with user-local desktop installer
cp "$BIN" "$OUT/portable/txplayer"
chmod 0755 "$OUT/portable/txplayer"
cp "$ROOT/packaging/linux/txplayer.desktop" "$OUT/portable/txplayer.desktop"
cp "$ROOT/assets/AppIcon.png" "$OUT/portable/txplayer.png"
cp "$ROOT/assets/AppIcon.svg" "$OUT/portable/txplayer.svg"
cp "$ROOT/README.md" "$OUT/portable/README.md"
cp "$ROOT/LICENSE" "$OUT/portable/LICENSE"
cat > "$OUT/portable/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$HOME/.local/bin" \
         "$HOME/.local/share/applications" \
         "$HOME/.local/share/icons/hicolor/256x256/apps" \
         "$HOME/.local/share/icons/hicolor/scalable/apps"
install -m 0755 "$DIR/txplayer" "$HOME/.local/bin/txplayer"
install -m 0644 "$DIR/txplayer.png" "$HOME/.local/share/icons/hicolor/256x256/apps/txplayer.png"
if [[ -f "$DIR/txplayer.svg" ]]; then
    install -m 0644 "$DIR/txplayer.svg" "$HOME/.local/share/icons/hicolor/scalable/apps/txplayer.svg"
fi
BIN_PATH="$HOME/.local/bin/txplayer"
ESCAPED_BIN="${BIN_PATH//\\/\\\\}"
ESCAPED_BIN="${ESCAPED_BIN//\"/\\\"}"
ESCAPED_BIN="${ESCAPED_BIN//\$/\\\$}"
ESCAPED_BIN="${ESCAPED_BIN//\`/\\\`}"
{
    while IFS= read -r line || [[ -n "$line" ]]; do
        if [[ "$line" == Exec=txplayer* ]]; then
            printf 'Exec="%s"%s\n' "$ESCAPED_BIN" "${line#Exec=txplayer}"
        else
            printf '%s\n' "$line"
        fi
    done < "$DIR/txplayer.desktop"
} > "$HOME/.local/share/applications/txplayer.desktop"
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$HOME/.local/share/applications" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$HOME/.local/share/icons/hicolor" >/dev/null 2>&1 || true
fi
echo "Installed TxPlayer to $HOME/.local/bin/txplayer"
EOF
chmod 0755 "$OUT/portable/install.sh"

tar -czf "$OUT/txplayer-v${VER}-linux-x86_64.tar.gz" -C "$OUT/portable" .

printf '%s\n' "$OUT/txplayer-v${VER}-linux-x86_64.tar.gz"
