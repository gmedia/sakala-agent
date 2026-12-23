#!/bin/sh
# Packages the binaries as the GitHub release publishes them: one asset per
# binary and a SHA256SUMS that names each asset without a folder, so
# `sha256sum -c SHA256SUMS` works where the assets were downloaded. Then
# verifies exactly that, in a folder holding only the published files.
#
#   scripts/package-release.sh <folder with the built binaries> <dist folder>
#
# The release workflow runs it on the release build, CI on the debug build.
set -eu

# Keep in step with `files:` of the publish step in .github/workflows/release.yml.
binaries="sakala-agent sakala-edge sakala-egress-watch"
asset_suffix="-linux-x86_64"

if [ "$#" -ne 2 ]; then
    printf 'usage: %s <binary folder> <dist folder>\n' "$0" >&2
    exit 2
fi
binary_dir=$1
dist=$2

mkdir -p "$dist"
assets=""
for binary in $binaries; do
    asset="$binary$asset_suffix"
    cp "$binary_dir/$binary" "$dist/$asset"
    chmod 0755 "$dist/$asset"
    assets="${assets:+$assets }$asset"
done
# shellcheck disable=SC2086 # one word per asset name
(cd "$dist" && sha256sum -- $assets >SHA256SUMS)

download=$(mktemp -d)
trap 'rm -rf "$download"' EXIT
for file in $assets SHA256SUMS; do
    cp "$dist/$file" "$download/"
done
(cd "$download" && sha256sum --check --strict SHA256SUMS)

listed=$(awk '{ print $2 }' "$dist/SHA256SUMS" | tr '\n' ' ')
if [ "$listed" != "$assets " ]; then
    printf "SHA256SUMS lists '%s', not the assets '%s'.\n" "$listed" "$assets" >&2
    exit 1
fi
