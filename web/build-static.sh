#!/bin/sh
# Static build for GitHub Pages into web/dist (gitignored): the page, plus the Iroh wasm in iroh/.
# BASE is the path the site is served under (default /faden/).
set -eu
cd "$(dirname "$0")"
BASE="${BASE:-/faden/}"
iroh/build.sh
rm -rf dist
bun build index.html --outdir dist --minify --public-path "$BASE"
mkdir dist/iroh
cp iroh/pkg/faden_iroh_web.js iroh/pkg/faden_iroh_web_bg.wasm dist/iroh/
ls -lR dist
