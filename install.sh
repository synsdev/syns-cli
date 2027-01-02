#!/bin/sh
# Installs the latest syns where the next line of a script, an agent's shell and a new terminal find it:
#
#     curl -fsSL https://install.syns.dev/install.sh | sh && syns --version
#
# This script picks the folder and, where that one is not enough, links syns from /usr/local/bin. The download is done by
# syns-installer.sh of the same release, which cargo-dist generates. Nothing runs before the last line, so a script cut
# off on its way does nothing. Tested by tests/install/matrix.sh.

main() {
  dir='' ready='' made=''
  tmp=$(mktemp -d) || exit 1
  trap clean_up EXIT
  trap 'exit 1' HUP INT TERM

  # A caller that says where gets the generated installer as it is.
  if [ -z "${SYNS_INSTALL_DIR:-}${SYNS_UNMANAGED_INSTALL:-}${CARGO_DIST_FORCE_INSTALL_DIR:-}" ]; then
    HOME=${HOME:-$(eval "echo ~$(id -un)")}
    HOME=${HOME%/}
    export HOME
    pick_folder
  fi
  fetch_installer || { echo "syns: could not download the installer from $url" >&2; exit 1; }
  if [ -n "$dir" ]; then
    case $dir in
      ?*/bin) export SYNS_INSTALL_DIR="${dir%/bin}" ;;
      *) export SYNS_UNMANAGED_INSTALL="$dir" ;;
    esac
    export SYNS_DISABLE_UPDATE=1 # no receipt: nothing reads it
    link_folder
  fi
  run_installer "$@" || exit
  [ -n "$dir" ] && [ -e "$dir/syns" ] || exit 0 # --help installs nothing
  made=''
  [ -n "$ready" ] || printf '\nTo use syns in this shell, run:\n\nexport PATH="%s:$PATH"\n' \
    "$(printf '%s\n' "$dir" | sed 's/["$`\]/\\&/g')"
}

# Sets $dir, and $ready when PATH already leads to it. Exits when the syns that is there is not ours to replace.
pick_folder() {
  # bash and busybox also name a file that cannot be run.
  if found=$(command -v syns) && [ -x "$found" ]; then ready=1; else found=''; fi
  for folder in "${CARGO_HOME:-$HOME/.cargo}/bin" "$HOME/.local/bin" /usr/local/bin \
    /opt/homebrew/bin /home/linuxbrew/.linuxbrew/bin; do
    [ -z "$found" ] && [ -f "$folder/syns" ] && [ -x "$folder/syns" ] && found=$folder/syns
  done
  if [ -z "$found" ]; then
    dir=$HOME/.local/bin
    [ "$(id -u)" != 0 ] || dir=/usr/local/bin
    case $dir in /*) ;; *) echo "syns: HOME is not set, and this user has no home" >&2; exit 1 ;; esac
    on_path "$dir" && ready=1
    return 0
  fi

  file=$found
  while target=$(readlink "$file"); do
    case $target in /*) file=$target ;; *) file=${file%/*}/$target ;; esac
  done
  dir=$(cd -P "${file%/*}" && pwd)
  case $dir/ in
    /opt/homebrew/* | */Cellar/* | /home/linuxbrew/*) managed 'Homebrew' 'brew upgrade syns' ;;
    /nix/store/*) managed 'Nix' 'nix profile upgrade syns' ;;
    */scoop/*) managed 'Scoop' 'scoop update syns' ;;
  esac
  case ${file##*/} in
    syns | syns.exe) ;;
    *) echo "syns: $found is a link to $file, which this installer does not replace. Nothing was installed." >&2; exit 1 ;;
  esac
  if [ ! -w "$dir" ]; then
    echo "syns is already in $dir, which you cannot write to. Nothing was installed. To update it, run:"
    echo 'curl -fsSL https://install.syns.dev/install.sh | sudo sh'
    [ -n "$ready" ] && syns --version >/dev/null 2>&1 && exit 0
    exit 1
  fi
}

managed() {
  echo "syns is already installed by $1, in ${found%/*}. Nothing was installed. To update it, run: $2"
  [ -n "$ready" ] && exit 0
  echo "syns: ${found%/*} is not on your PATH" >&2
  exit 1
}

# Before the installer runs, because it edits the profiles of a folder that PATH does not lead to.
link_folder() {
  # Whatever this PATH holds: a script that exported the folder for itself says nothing about the shells that come next.
  if [ "$(uname)" = Linux ] && [ "$dir" != /usr/local/bin ] && on_path /usr/local/bin; then
    # -k: a password typed a moment ago does not count as passwordless.
    link /usr/local/bin "sudo -k -n" && ready=1
  fi
  [ -n "$ready" ] && return
  # An `if`, so that no link is no failure: a caller's `sh -e` would stop here.
  if { on_path "$HOME/.local/bin" && link "$HOME/.local/bin"; } || { on_path /usr/local/bin && link /usr/local/bin; }; then
    ready=1
  fi
}

# link <folder> [<sudo>]: true when its syns is this one. What else is there is never replaced.
link() {
  target=$(readlink "$1/syns")
  [ "$1/syns" -ef "$dir/syns" ] || [ "$target" = "$dir/syns" ] && return
  # Except a dead link into this home: an earlier copy of this user's, since deleted.
  case $target in "$HOME"/*) dead=$target ;; *) dead='' ;; esac
  [ -e "$1/syns" ] || { [ -L "$1/syns" ] && [ -z "$dead" ]; } && return 1
  mkdir -p "$1" 2>/dev/null
  { ln -sf "$dir/syns" "$1/syns" || ${2:-false} ln -sf "$dir/syns" "$1/syns"; } 2>/dev/null && made=$1/syns
}

fetch_installer() {
  url=${SYNS_INSTALLER_GITHUB_BASE_URL:-https://github.com}/synsdev/syns-cli/releases/latest/download/syns-installer.sh
  for try in 1 2 3; do
    [ "$try" = 1 ] || sleep 1
    if command -v curl >/dev/null; then curl -fsSL "$url"; else wget -qO- "$url"; fi >"$tmp/installer.sh" && return
  done
  return 1
}

run_installer() {
  # Its own folder first on PATH stops its profile edit, and its warning that the link shadows what it installed.
  [ -n "$dir" ] && [ -n "$ready" ] && PATH=$dir:$PATH
  for try in 1 2 3; do
    [ "$try" = 1 ] || sleep 1
    # Its errors are shown as they come and kept, to tell a failed download from a refusal.
    { { sh "$tmp/installer.sh" "$@"; echo $? >"$tmp/code"; } 2>&1 >&3 | tee "$tmp/errors" >&2; } 3>&1
    code=$(cat "$tmp/code")
    if [ "$code" = 0 ] || ! grep -q 'failed to download' "$tmp/errors"; then break; fi
  done
  return "$code"
}

on_path() {
  case :$PATH: in *":$1:"*) ;; *) return 1 ;; esac
}

clean_up() {
  rm -rf "$tmp" || :
  [ -z "$made" ] || rm -f "$made" 2>/dev/null || sudo -k -n rm -f "$made"
}

main "$@"
