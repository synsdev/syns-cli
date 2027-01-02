#!/bin/sh
# assets.sh <folder> [released]: fills a folder with what a release holds, for matrix.sh and macos.sh: the installers made
# from this checkout and the last release's archives, or with `released` all of the last release. Needs gh and dist.
set -eu
mkdir -p "$1"
gh release download --repo synsdev/syns-cli --dir "$1" --clobber --pattern '*'
[ "${2:-}" = released ] && exit
here=$(cd "$1" && pwd)
cd "$(dirname "$0")/../.."
dist build --artifacts=global
cp install.sh target/distrib/syns-installer.sh target/distrib/syns-installer.ps1 "$here"
