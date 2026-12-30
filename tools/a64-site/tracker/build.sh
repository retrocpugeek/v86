#!/bin/sh
# Assembles the vehicle tracker's page in <site>/tracker/ (build.sh runs it).
# Its files go in a directory named after their contents, so a browser never
# mixes cached old ones with new.
#
#   tools/a64-site/tracker/build.sh build/a64-site
#
# firmware.bin is the tracker's own firmware (from the tracker's repository:
# make firmware there, then copy build/tracker.bin here).
set -eu
[ $# -eq 1 ] || { echo "usage: $0 <site>" >&2; exit 1; }
SITE=$(mkdir -p "$1" && cd "$1" && pwd)
cd "$(dirname "$0")/../../.."
SRC=tools/a64-site/tracker
FILES="$SRC/app.js $SRC/map.js $SRC/worker.js $SRC/sim.js $SRC/lorawan.js $SRC/formats.js $SRC/firmware.bin $SRC/routes.json build/v86-cm.wasm"
V=$(cat $FILES | sha256sum | cut -c1-12)
rm -rf "${SITE:?}/tracker"
mkdir -p "$SITE/tracker/$V"
cp $FILES "$SITE/tracker/$V/"
cp "$SRC/LICENSES.txt" "$SITE/tracker/"
sed "s|src=\"app.js\"|src=\"$V/app.js\"|" "$SRC/index.html" > "$SITE/tracker/index.html"
echo "tracker page in $SITE/tracker ($V)"
