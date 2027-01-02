#!/bin/bash
# matrix.sh <installer> [<assets>]: runs an installer as setup scripts do, in a fresh container per row, and asks each kind
# of shell for `syns`. Exits 1 when a row differs from what is expected, 2 when it could not run.
#
# <assets> is a folder assets.sh made (target/install-assets). The release address answers from there, so nothing
# is downloaded from GitHub. IMAGES picks images, ROWS rows, JOBS how many run at once.
set -u
here=$(cd "$(dirname "$0")" && pwd)
server=http://127.0.0.1:8000
tag() { echo "${PREFIX:=syns-install}:$(tr -c 'a-zA-Z0-9\n' - <<<"$1")"; }
stop() { echo "matrix: $*" >&2; exit 2; }

# ---- One row: `matrix.sh --row <image> <row>` ----

report() { echo "$1 $image $row: $2"; [ "$1" = ok ] || failed=1; }
is() { if [ "$2" = "$3" ]; then report ok "$1"; else report "NOT OK" "$1 (wanted '$2', got '$3')"; fi; }
yes() { # <what> <command>: what a failing one said is shown
  local what=$1 got; shift
  if got=$("$@" 2>&1); then report ok "$what"; else report "NOT OK" "$what (exit $?: $(tail -n 3 <<<"$got"))"; fi
}
no() { local what=$1; shift; if "$@" >/dev/null 2>&1; then report "NOT OK" "$what"; else report ok "$what"; fi; }

as() { local user=$1; shift; docker exec -u "$user" -e PATH="$path" "$box" "$@"; }
root() { as root sh -c "$1"; }
says() { grep -qF -- "$1" <<<"$out"; }

# A setup script of <user>: installs, then runs syns on its next line. What the installer printed goes to $out, its exit
# code to $code, whether the next line found syns to $next.
install() { # <user> [<release address>] [<lines before>] [<the install line>]
  local line=${4:-"curl -fsSL $server/ok/install.sh | sh"}
  out=$(as "$1" sh -c "exec 2>&1; export SYNS_INSTALLER_GITHUB_BASE_URL=${2:-$server/ok}; ${3:-:}
    $line; echo \"CODE=\$?\"; syns --version >/dev/null && echo NEXT=yes || echo NEXT=no")
  code=$(sed -n 's/^CODE=//p' <<<"$out") next=$(sed -n 's/^NEXT=//p' <<<"$out")
  out=$(sed '/^CODE=/,$d' <<<"$out")
}
# The line the guide gives: it may only pass when syns runs.
line_fails() { # <what> <release address> <the install line>
  no "$1: the line with && syns --version fails" as "$user" \
    sh -c "export SYNS_INSTALLER_GITHUB_BASE_URL=$2; $3 && syns --version"
}
nothing_left() { is "$1: nothing left behind" '' "$(root "find / -xdev \( -name syns -o -path '*/bin/tmp.*' \) 2>/dev/null")"; }

home() { root "echo ~$1"; }
profiles() { root "cd ~$1 && cat .profile .bashrc .bash_profile .bash_login .zshrc .zshenv .config/fish/conf.d/* 2>/dev/null | cksum"; }
everything() { root "cd ~$1 && find . -type f -exec cksum {} + | sort"; }
copies() { is "one copy, $1" "$1" "$(root 'find / -xdev -name syns -type f 2>/dev/null')"; }
old() { as "$1" sh -c 'mkdir -p ~/.cargo/bin && printf "#!/bin/sh\necho old\n" >~/.cargo/bin/syns && chmod +x ~/.cargo/bin/syns'; }
updated() { no "the old copy was replaced" root "grep -q 'echo old' ~$1/.cargo/bin/syns"; }

fresh_shells() { # <user>: shells that start after the install, with the image's PATH or the one the row gives
  yes "$1: sh -c" as "$1" sh -c 'syns --version'
  yes "$1: bash -c" as "$1" bash -c 'syns --version'
}
login_shell() { yes "$1: login shell" root "su - $1 -c 'syns --version'"; }
ready() { # <user>: installed, and every shell has it
  is "exit code" 0 "$code"
  is "next line of the script" yes "$next"
  no "no warning, and no command left to run" grep -qE 'WARN|export PATH|source ' <<<"$out"
  fresh_shells "$1"
}
needs_command() { # <user>: R4, no folder every shell has
  is "exit code" 0 "$code"
  no "no link" root 'ls -d /usr/local/bin/syns'
  login_shell "$1"
  yes "the last line printed makes it work now" as "$1" sh -c "$(tail -n 1 <<<"$out")
    syns --version"
}
upgrades() { # <user> <binary>
  local before; before=$(root "stat -c %i $2")
  yes "$1: syns upgrade" docker exec -u "$1" -e _INTERNAL_GH_API_BASE=$server/api -e _INTERNAL_GH_DOWNLOAD_BASE=$server/ok \
    "$box" "$2" upgrade --force --no-attestation
  no "syns upgrade replaced $2" [ "$before" = "$(root "stat -c %i $2")" ]
}

row_root() { # R1, R6
  local before; before=$(everything root)
  install root
  is "no file of root's home changed" "$before" "$(everything root)"
  ready root
  login_shell root
  yes "another user" as plain sh -c 'syns --version'
  copies /usr/local/bin/syns
  upgrades root /usr/local/bin/syns
  fresh_shells plain
}
row_sudo() { # R2, R5d, R6
  local before; before=$(profiles free)
  for run in first second; do
    install free
    ready free
    login_shell free
    yes "root" root 'syns --version'
    copies "$(home free)/.local/bin/syns"
    is "$run run: the link" "$(home free)/.local/bin/syns" "$(root 'readlink /usr/local/bin/syns')"
    is "the binary is theirs" free "$(root 'stat -c %U ~free/.local/bin/syns')"
    is "no profile changed" "$before" "$(profiles free)"
  done
  upgrades free "$(home free)/.local/bin/syns"
  ready free
}
row_plain() { install plain; needs_command plain; } # R4

row_exported() { # R2b
  install free '' 'export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"'
  ready free
}
row_typed() { # R2c: a password typed a moment ago is no passwordless sudo
  as typed sh -c 'echo pw | sudo -S true' 2>/dev/null
  yes "sudo remembers the password" as typed sudo -n true
  install typed
  needs_command typed
}
row_one() { install one; needs_command one; } # R2c
row_on_path() { # R3, R6
  path=$(home plain)/.local/bin:$path
  local before; before=$(profiles plain)
  install plain
  ready plain
  is "no profile changed" "$before" "$(profiles plain)"
  upgrades plain "$(home plain)/.local/bin/syns"
  yes "plain: sh -c after it" as plain sh -c 'syns --version'
}
row_old_root() { old root; install root; ready root; copies /root/.cargo/bin/syns; updated root; } # R5
row_old_sudo() { old free; install free; ready free; yes root root 'syns --version'; copies "$(home free)/.cargo/bin/syns"; updated free; }
row_old_plain() { old plain; install plain; needs_command plain; copies "$(home plain)/.cargo/bin/syns"; updated plain; }
row_old_on_path() { # R5, R6
  path=$(home plain)/.cargo/bin:$path
  old plain; install plain; ready plain; copies "$(home plain)/.cargo/bin/syns"; updated plain
  upgrades plain "$(home plain)/.cargo/bin/syns"
}
row_roots() { # R5b
  install root
  install plain
  is "exit code" 0 "$code"
  yes "names the folder" says /usr/local/bin
  fresh_shells plain
  copies /usr/local/bin/syns
}
row_other_name() { # R5c
  root 'mkdir -p /opt/mise && cp /bin/true /opt/mise/mise && ln -s /opt/mise/mise /usr/local/bin/syns'
  install free
  is "exit code" 1 "$code"
  yes "names its path" says /opt/mise/mise
  is "nothing installed" /usr/local/bin/syns "$(root "find / -xdev -name syns 2>/dev/null")"
}
row_linked() { # R5d: ~/.local/bin on PATH, and its syns a link to ~/.cargo/bin/syns
  path=$(home plain)/.local/bin:$path
  old plain
  as plain sh -c 'mkdir -p ~/.local/bin && ln -s ~/.cargo/bin/syns ~/.local/bin/syns'
  local before; before=$(profiles plain)
  install plain
  ready plain
  copies "$(home plain)/.cargo/bin/syns"
  updated plain
  is "the link is kept" "$(home plain)/.cargo/bin/syns" "$(root 'readlink ~plain/.local/bin/syns')"
  is "no profile changed" "$before" "$(profiles plain)"
}
row_foreign_file() { # rule 4: what is in the link's place is not replaced
  root 'echo theirs >/usr/local/bin/syns'
  install free '' : "curl -fsSL $server/ok/install.sh | bash" # whose command -v finds it
  is "exit code" 0 "$code"
  is "the file is kept" theirs "$(root 'cat /usr/local/bin/syns')"
  login_shell free
}
row_dead_link() { # rule 4: of an earlier copy of theirs, replaced; of someone else's, kept
  root 'ln -s ~free/.cargo/bin/syns /usr/local/bin/syns'
  install free
  ready free
  root 'rm ~free/.local/bin/syns; ln -sf ~plain/.cargo/bin/syns /usr/local/bin/syns'
  install free
  is "exit code" 0 "$code"
  is "another's link is kept" "$(home plain)/.cargo/bin/syns" "$(root 'readlink /usr/local/bin/syns')"
}
row_fails() { # R8
  local user=free size cuts n
  local get="curl -fsSL $server/ok/install.sh"
  line_fails "the address is blocked" $server/ok "curl -fsSL http://127.0.0.1:1/install.sh | sh"
  nothing_left "the address is blocked"
  for user in free root plain; do
    line_fails "$user: the release is blocked" http://127.0.0.1:1 "$get | sh"
    line_fails "$user: the archive is cut off" $server/cut "$get | sh"
    line_fails "$user: the release's installer is cut off" $server/cut-installer "$get | sh"
    nothing_left "$user"
  done
  user=free
  # Every cut up to the script's last line, which is the call of it all.
  size=$(root "$get | wc -c") cuts=$((size - 7))
  for n in $(seq 0 25); do cuts="$cuts $(((size - 10) * n / 25))"; done
  no "the script is cut off: the line with && syns --version fails" as free sh -c "
    export SYNS_INSTALLER_GITHUB_BASE_URL=$server/ok
    for n in $cuts; do $get | head -c \$n | sh && syns --version && exit 0; done; exit 1"
  nothing_left "the script is cut off"
  old free
  install free $server/cut
  is "an update is cut off: the exit code" 1 "$code"
  is "an update is cut off: the old copy answers" old "$(as free sh -c '~/.cargo/bin/syns --version')"
  no "an update is cut off: no link" root 'ls -d /usr/local/bin/syns'
  root 'rm ~free/.cargo/bin/syns; rm "$(command -v curl)"'
  line_fails "no curl" $server/ok "$get | sh"
  nothing_left "no curl"
}
row_brew() { # R9
  local prefix=/home/linuxbrew/.linuxbrew
  root "mkdir -p $prefix/Cellar/syns/1/bin $prefix/bin && cp /bin/true $prefix/Cellar/syns/1/bin/syns && ln -s ../Cellar/syns/1/bin/syns $prefix/bin/syns"
  install free
  is "off PATH: exit code" 1 "$code"
  yes "off PATH: its folder is named" says $prefix/bin
  path=$prefix/bin:$path
  install free
  is "exit code" 0 "$code"
  yes "brew upgrade syns is named" says 'brew upgrade syns'
  copies $prefix/Cellar/syns/1/bin/syns
}
row_chosen() { # R10
  install free '' 'export SYNS_INSTALL_DIR="$HOME/x"'
  is "exit code" 0 "$code"
  copies "$(home free)/x/bin/syns"
  no "no link" root 'ls -d /usr/local/bin/syns'
}
row_help() { # an installer that installs nothing leaves no link
  install free '' : "curl -fsSL $server/ok/install.sh | sh -s -- --help"
  is "exit code" 0 "$code"
  nothing_left "--help"
}
row_no_home() { install free '' 'unset HOME'; ready free; copies "$(home free)/.local/bin/syns"; }
row_no_name() { # a user with no home at all
  install 1234 '' 'cd /tmp; unset HOME'
  is "exit code" 1 "$code"
  nothing_left "no home"
}
strict() { # <shell>: one that stops at a failure or an unset variable, with no folder every shell has, and as root
  local get="curl -fsSL $server/ok/install.sh"
  install plain $server/cut : "$get | $1"
  is "$1: the archive is cut off: exit code" 1 "$code"
  yes "$1: the archive is cut off: it says so" says 'failed to download'
  install plain "$server/once-$box" : "$get | $1"
  needs_command plain
  install root '' : "$get | $1"
  ready root
}
row_sh_e() { strict 'sh -e'; }
row_bash_e() { strict 'bash -e'; }
row_bash_eu() { strict 'bash -euo pipefail'; }
row_busybox_eu() { strict 'busybox sh -eu'; }
row_quote() { # a home whose name the printed command has to escape
  install plain '' "export HOME='/tmp/a\"\$b'; mkdir \"\$HOME\""
  is "exit code" 0 "$code"
  yes "the last line printed makes it work now" as plain sh -c "$(tail -n 1 <<<"$out")
    syns --version"
}
row_bash() { install free '' : "curl -fsSL $server/ok/install.sh | bash"; ready free; }
row_busybox() { install free '' : "curl -fsSL $server/ok/install.sh | busybox sh"; ready free; }
row_wget() { root 'rm "$(command -v curl)"'; install free '' : "wget -qO- $server/ok/install.sh | sh"; ready free; }
row_retry() { install free "$server/once-$box"; ready free; } # each file's first download fails
row_refused() { # R7
  install root '' : "if command -v curl >/dev/null; then curl -fsSL $server/ok/install.sh; else wget -qO- $server/ok/install.sh; fi | sh"
  is "exit code" 1 "$code"
  is "refused by name, once" 1 "$(grep -cE 'ERROR.*for your platform .*-linux-' <<<"$out")"
  nothing_left refused
}

if [ "$1" = --row ]; then
  image=$2 row=$3 failed='' box=$PREFIX-$(tr -c 'a-zA-Z0-9\n' - <<<"$2")-$3
  docker run -d --rm --name "$box" --network "container:$PREFIX-server" "$(tag "$image")" sleep 1800 >/dev/null || { echo "NOT OK $image $row: no container"; exit 1; }
  path=$(docker exec "$box" printenv PATH)
  lines=$("row_$row"; exit "${failed:-0}"); failed=$?
  echo "$lines"
  docker rm -f "$box" >/dev/null
  exit $failed
fi

# ---- All of them ----

[ -f "${1:-}" ] || stop "usage: matrix.sh <installer> [<assets>]"
installer=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
assets=$(cd "${2:-$here/../../target/install-assets}" && pwd) || stop "no assets: run assets.sh"
[ -f "$assets/syns-installer.sh" ] || stop "no syns-installer.sh in $assets: run assets.sh"
export PREFIX=${PREFIX:-syns-install}

supported="ubuntu:24.04 ubuntu:22.04 debian:12 fedora:41 amazonlinux:2023 node:22-bookworm python:3.12-slim
  mcr.microsoft.com/devcontainers/base:ubuntu-24.04"
refused="alpine:3.20 buildpack-deps:bullseye-curl" # musl, and Debian 11 with curl
once="exported typed one on_path old_root old_sudo old_plain old_on_path roots other_name linked foreign_file dead_link fails brew
  chosen help no_home no_name bash busybox wget retry sh_e bash_e bash_eu busybox_eu quote" # on debian:12 alone: nothing in them depends on the image

rows=''
for image in ${IMAGES:-$supported $refused}; do
  case " $refused " in
    *" $image "*) docker pull -q "$image" >/dev/null && docker tag "$image" "$(tag "$image")"; of=refused ;;
    *) docker build -q -t "$(tag "$image")" --build-arg BASE="$image" "$here" >/dev/null; of="root sudo plain" ;;
  esac || stop "no image $image"
  [ "$image" = debian:12 ] && of="$of $once"
  for row in $of; do
    case " ${ROWS:-$row} " in *" $row "*) rows="$rows$image $row
" ;; esac
  done
done

trap 'docker rm -f $(docker ps -aq --filter "name=^$PREFIX-") >/dev/null 2>&1' EXIT
docker run -d --rm --name "$PREFIX-server" -v "$here:/tests:ro" -v "$installer:/install.sh:ro" -v "$assets:/assets:ro" \
  python:3.12-slim python3 /tests/server.py /install.sh /assets >/dev/null || stop "no server"
for try in $(seq 30); do
  docker exec "$PREFIX-server" python3 -c 'import socket; socket.create_connection(("127.0.0.1", 8000))' 2>/dev/null && break
  [ "$try" -lt 30 ] || stop "the server does not answer"
  sleep 1
done

printf %s "$rows" | xargs -P "${JOBS:-4}" -L 1 "$0" --row && echo "matrix: every row as expected" ||
  { echo "matrix: rows differ, see NOT OK"; exit 1; }
