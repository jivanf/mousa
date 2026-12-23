#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -sm)" == "Linux x86_64" ]] || { echo 'Expected x86_64 Linux' >&2; exit 1; }
mkdir -p target/playback
cd target/playback

fetch() {
  if ! echo "$2  $1" | sha256sum --check --status 2>/dev/null; then
    curl --fail --silent --show-error --location --retry 3 "$3" -o "$1.download"
    echo "$2  $1.download" | sha256sum --check --status
    mv "$1.download" "$1"
  fi
}
fetch deno.zip 8ce63c0f2940d01c56d01c24669876398f2308ace98791f0648e882e09cb2b63 \
  https://github.com/denoland/deno/releases/download/v2.9.10/deno-x86_64-unknown-linux-gnu.zip
fetch Deno-License.txt f62497fffecc0852960c8d3e6934b9db86d16396e9b604072e923892cae3a588 \
  https://raw.githubusercontent.com/denoland/deno/v2.9.10/LICENSE.md
# Distribution packages may lack the EJS solver or predate --js-runtimes.
fetch yt-dlp 57fb976d662123be366065e364f0f4a8924007c2988c7b1ca3b309201333cc7a \
  https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp_linux
fetch yt-dlp-License.txt 7e12e5df4bae12cb21581ba157ced20e1986a0508dd10d0e8a4ab9a4cf94e85c \
  https://raw.githubusercontent.com/yt-dlp/yt-dlp/2026.12.12/LICENSE
unzip -oq deno.zip deno
chmod 755 deno yt-dlp
tar -czf playback.tar.gz deno Deno-License.txt yt-dlp yt-dlp-License.txt
printf '%s\n' "$PWD/playback.tar.gz"
