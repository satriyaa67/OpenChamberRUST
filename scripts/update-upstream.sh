#!/bin/bash
# Moves compat.json to the newest original release (or to the version given).
#
# Every ported module is compared with the new original on its own. A module that no
# longer gives the same answers is left out, and the original server handles its routes.
# If forwarding, sign-in or refusals break, nothing changes and the script fails.
set -euo pipefail
cd "$(dirname "$0")/.."

modules="ui-static fs-list fs-directory-stat fs-search fs-read fs-write fs-change fs-upload git-read git-refs git-range git-diff git-stage"
core="settings_leave_changes_to_the_original refusals_survive with_a_password streams_and_sockets_pass_through"

current=$(node -p 'require("./compat.json").upstreamVersion')
version=${1:-$(npm view @openchamber/web@latest version)}
case $version in
    *[!0-9.]* | "") echo "not a release version: $version" >&2; exit 1 ;;
esac
if [ "$version" = "$current" ]; then
    echo "up to date: $current"
    exit 0
fi

logs=$(mktemp -d)
cp compat.json "$logs/compat.json"
restore() { cp "$logs/compat.json" compat.json; }
trap 'restore; rm -rf "$logs"' EXIT

write_compat() { # enabled modules
    node -e '
        const [version, ...modules] = process.argv.slice(1);
        const text = JSON.stringify({ upstreamVersion: version, modules }, null, 2);
        require("fs").writeFileSync("compat.json", text + "\n");
    ' "$version" "$@"
}

# A second try keeps a slow machine from switching a module off.
passes() { # log name, test filters
    local log=$1
    shift
    cargo test --quiet --test contract -- "$@" > "$logs/$log" 2>&1 ||
        cargo test --quiet --test contract -- "$@" > "$logs/$log" 2>&1
}

echo "original server: $current -> $version"
scripts/fetch-upstream.sh "$version"

# shellcheck disable=SC2086
write_compat $modules
cargo test --quiet --no-run
kept=()
dropped=()
for module in $modules; do
    if passes "$module" "module_${module//-/_}"; then
        kept+=("$module")
    else
        dropped+=("$module")
        echo "--- $module"
        grep -A4 "panicked at" "$logs/$module" | cut -c1-600 || true
    fi
done

write_compat ${kept[@]+"${kept[@]}"}
# shellcheck disable=SC2086
if ! passes core $core; then
    tail -n 60 "$logs/core"
    echo "forwarding does not work with $version; staying on $current" >&2
    exit 1
fi

trap 'rm -rf "$logs"' EXIT
echo "now on $version"
echo "answered in Rust: ${kept[*]:-nothing}"
echo "switched off: ${dropped[*]:-none}"
