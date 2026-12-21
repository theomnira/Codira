#!/usr/bin/env bash
# Build the stock mdBook site on a Linux x86-64 Cloudflare Pages runner.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
archive=mdbook-v0.4.52-x86_64-unknown-linux-gnu.tar.gz
curl -fsSL --retry 3 "https://github.com/rust-lang/mdBook/releases/download/v0.4.52/$archive" -o "$tmp/$archive"
echo "c0b903f01dd8f4edc644372ad2b80b1fdddd12552d37b6a098657cbd8eddd768  $tmp/$archive" | sha256sum -c -
tar -xzf "$tmp/$archive" -C "$tmp" mdbook
"$tmp/mdbook" build
