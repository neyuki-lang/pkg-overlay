#!/bin/sh
# Builds the native library for this machine (or TARGET=<triple>) and copies
# it to where neyuki.toml's [native] section expects it.
set -eu
cd "$(dirname "$0")/.."
target=${TARGET:-$(rustc -vV | sed -n 's/^host: //p')}
arch=${target%%-*}
case "$target" in
    *-linux-*) key="$arch-linux"; file="libjanis_overlay.so" ;;
    *-windows-*) key="$arch-windows"; file="janis_overlay.dll" ;;
    *) echo "unsupported target $target (overlay supports Linux and Windows)" >&2; exit 1 ;;
esac
cargo build --release --target "$target"
mkdir -p "native/$key"
cp "target/$target/release/$file" "native/$key/$file"
echo "staged native/$key/$file"
