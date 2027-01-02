#!/bin/bash
# macos.sh <installer> [<assets>]: the rows of matrix.sh that macOS has, each in a home of its own. Exits 1 when one differs.
# It writes only to a temporary folder. The Mac must have no `syns` of Homebrew's or in /usr/local/bin.
set -u
here=$(cd "$(dirname "$0")" && pwd)
assets=${2:-$here/../../target/install-assets}
server=http://127.0.0.1:8123
stock=/usr/bin:/bin:/usr/sbin:/sbin # what launchd gives an app; a terminal's own comes from /etc/paths
tmp=$(mktemp -d) failed=''
python3 "$here/server.py" "$1" "$assets" 8123 &
trap 'kill $!; wait 2>/dev/null; rm -rf "$tmp"' EXIT
curl -fs --retry 10 --retry-connrefused --retry-delay 1 -o /dev/null $server/ok/install.sh || exit 2

is() { if [ "$2" = "$3" ]; then echo "ok macos $row: $1"; else echo "NOT OK macos $row: $1 (wanted '$2', got '$3')"; failed=1; fi; }
in_home() { env -i HOME="$home" PATH="$path" TERM=dumb SYNS_INSTALLER_GITHUB_BASE_URL=$server/ok "$@"; }
start() { row=$1 home=$tmp/$1 path=$stock; mkdir "$home"; }
install() { out=$(in_home sh -c "curl -fsSL $server/ok/install.sh | ${1:-sh}" 2>&1); is "exit code" 0 $?; }
old() { mkdir -p "$home/.cargo/bin"; printf '#!/bin/sh\necho old\n' >"$home/.cargo/bin/syns"; chmod +x "$home/.cargo/bin/syns"; }
copies() { is "one copy" "$1" "$(cd "$home" && find . -name syns -type f)"; }
needs_command() { # <folder>: a new terminal has it, and so has this shell after the last line printed
  is "a new terminal" "$1/syns" "$(in_home zsh -ilc 'command -v syns')"
  is "the last line printed makes it work now" "$1/syns" "$(in_home sh -c "$(tail -n 1 <<<"$out")
    syns --version >/dev/null && command -v syns")"
}

start stock # R4
install
needs_command "$home/.local/bin"
copies ./.local/bin/syns

for shell in 'sh -e' 'bash -eu'; do # shells that stop at a failure
  start "$shell"
  install "$shell"
  needs_command "$home/.local/bin"
done

start on_path # R3
path=$home/.local/bin:$stock
install
is "the process that installed" "$home/.local/bin/syns" "$(in_home sh -c 'syns --version >/dev/null && command -v syns')"
is "no profile" '' "$(find "$home" -maxdepth 1 -type f)"

start old # R5
old
install
needs_command "$(cd -P "$home" && pwd)/.cargo/bin"
copies ./.cargo/bin/syns
is "updated" '' "$(grep -l 'echo old' "$home/.cargo/bin/syns")"

start linked # R5d
old
mkdir -p "$home/.local/bin"
ln -s ../../.cargo/bin/syns "$home/.local/bin/syns"
path=$home/.local/bin:$stock
install
copies ./.cargo/bin/syns
is "updated" '' "$(grep -l 'echo old' "$home/.cargo/bin/syns")"
is "the link is kept" ../../.cargo/bin/syns "$(readlink "$home/.local/bin/syns")"
is "no profile" '' "$(find "$home" -maxdepth 1 -type f)"

exit "${failed:-0}"
