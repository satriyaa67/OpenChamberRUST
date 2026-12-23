#!/bin/sh
# Installs the published original server that compat.json names into ./upstream.
set -eu
cd "$(dirname "$0")/.."
version=${1:-$(sed -n 's/.*"upstreamVersion": "\([^"]*\)".*/\1/p' compat.json)}
mkdir -p upstream
[ -f upstream/package.json ] || echo '{"private":true}' > upstream/package.json
npm install --prefix upstream --no-audit --no-fund --save-exact "@openchamber/web@$version"
