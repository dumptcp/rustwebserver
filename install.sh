#!/bin/sh
# Installs or updates the server on a Linux machine: builds the program from
# source, makes a folder for your website, and runs the server as a service
# that starts again after a reboot. It is safe to run more than once.
#
#   curl -fsSL https://raw.githubusercontent.com/dumptcp/rustwebserver/main/install.sh | sudo sh
#
# To pick the website folder yourself, put it in front of sh:
#   ... | sudo ROOT=/srv/mysite sh
# To remove the server again (your website folder stays):
#   ... | sudo sh -s -- uninstall
#
# Run from a copy of the repository (sudo sh install.sh), it builds and
# installs that copy, with any changes you made to it.
set -eu

REPO=dumptcp/rustwebserver
NAME=rustwebserver
ABOUT="Rust web server"
BIN=/usr/local/bin/$NAME
UNIT=/etc/systemd/system/$NAME.service

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

fetch() { # fetch URL FILE
    if have curl; then
        curl -fsSL --retry 2 -o "$2" "$1"
    elif have wget; then
        wget -q -O "$2" "$1"
    fi
}

# True when this runs inside a copy of the repository.
in_repository() {
    [ -f Cargo.toml ] && grep -q "^name = \"$NAME\"" Cargo.toml
}

# Builds the program here, from the copy of the repository this runs in or
# from the current source. Rust goes into a temporary folder and is removed
# when this is done, so nothing else on the machine changes.
build() {
    say "Building $NAME here. That takes a few minutes."
    if ! have cc; then
        say "Installing a C compiler, which Rust needs..."
        if have apt-get; then
            apt-get update -qq && apt-get install -y -qq gcc libc6-dev >/dev/null
        elif have dnf; then
            dnf -y -q install gcc
        elif have yum; then
            yum -y -q install gcc
        elif have pacman; then
            pacman -S --noconfirm --needed gcc >/dev/null
        elif have zypper; then
            zypper -n -q install gcc
        elif have apk; then
            apk add --quiet build-base
        else
            die "install a C compiler (gcc), then run this again"
        fi
    fi
    if ! have cargo; then
        say "Getting Rust..."
        export CARGO_HOME="$tmp/cargo" RUSTUP_HOME="$tmp/rustup"
        fetch https://sh.rustup.rs "$tmp/rustup.sh"
        sh "$tmp/rustup.sh" -y -q --profile minimal --no-modify-path >/dev/null
        PATH="$CARGO_HOME/bin:$PATH"
    fi
    if in_repository; then
        src=$PWD
    else
        say "Getting the source..."
        src=$tmp/src
        mkdir "$src"
        fetch "https://github.com/$REPO/archive/refs/heads/main.tar.gz" "$tmp/src.tar.gz"
        tar -xzf "$tmp/src.tar.gz" -C "$src" --strip-components 1
    fi
    if [ "$(awk '/MemTotal|SwapTotal/ { kb += $2 } END { print int(kb / 1024) }' /proc/meminfo)" -lt 1000 ]; then
        say "Note: this machine has under 1 GB of memory. If the build stops, add swap"
        say "(see \"Build it yourself\" in the README) and run this again."
    fi
    (cd "$src" && CARGO_TARGET_DIR="$tmp/target" cargo build --release --locked)
    cp "$tmp/target/release/$NAME" "$tmp/$NAME"
}

[ "$(uname -s)" = Linux ] || die "this installer is for Linux. To build it elsewhere, see the README."
[ "$(id -u)" -eq 0 ] || die "this needs root: put sudo in front of sh"
have curl || have wget || die "install curl, then run this again"

# Prints "stopped" only when systemd clearly says the server is stopped:
# inactive or failed, with no process left. A unit that was never installed
# also says inactive. Prints "running" while it runs, starts or stops, and
# "unknown" when systemd cannot be asked.
state() {
    a=$(systemctl show -p ActiveState --value "$NAME" 2>/dev/null) || a=
    pid=$(systemctl show -p MainPID --value "$NAME" 2>/dev/null) || pid=
    case "$pid" in
        '' | *[!0-9]*) echo unknown; return ;;
    esac
    case "$a" in
        inactive | failed)
            if [ "$pid" -gt 0 ] && kill -0 "$pid" 2>/dev/null; then
                echo running
            else
                echo stopped
            fi ;;
        active | activating | reloading | deactivating) echo running ;;
        *) echo unknown ;;
    esac
}

# Waits a few seconds while the server is still stopping.
wait_stopped() {
    tries=0
    while [ "$(state)" = running ] && [ "$tries" -lt 5 ]; do
        sleep 1
        tries=$((tries + 1))
    done
}

if [ "${1:-}" = uninstall ]; then
    if [ -d /run/systemd/system ]; then
        # Stop and disable the service first. If it does not stop, keep its
        # files, so it can still be stopped with systemctl.
        err=$(systemctl disable --now "$NAME" 2>&1) || true
        wait_stopped
        if [ "$(state)" = running ]; then
            systemctl stop "$NAME" >/dev/null 2>&1 || true
            wait_stopped
        fi
        st=$(state)
        if [ "$st" != stopped ]; then
            [ -z "$err" ] || printf '%s\n' "$err" >&2
            if [ "$st" = running ]; then
                printf 'error: %s is still running, so it was not removed.\n' "$NAME" >&2
            else
                printf 'error: could not confirm that %s is stopped, so it was not removed.\n' "$NAME" >&2
            fi
            printf 'Stop it with: sudo systemctl stop %s\n' "$NAME" >&2
            printf 'Then run the uninstall again.\n' >&2
            exit 1
        fi
    fi
    rm -f "$UNIT" "$BIN"
    [ ! -d /run/systemd/system ] || systemctl daemon-reload
    say "Removed $NAME. Your website folder was left as it is."
    exit 0
fi

# Outside a copy of the repository, the source is downloaded as a tar file.
if ! in_repository && ! have tar; then
    die "install tar (on Ubuntu: sudo apt install -y tar), then run this again"
fi

# /var/tmp is on disk. /tmp is often memory, and too small for a build.
tmp=$(mktemp -d "/var/tmp/$NAME.XXXXXX" 2>/dev/null || mktemp -d)
trap 'rm -rf "$tmp"' EXIT

build
chmod 755 "$tmp/$NAME"
# Copied, then moved into place, so a running server can be replaced.
mkdir -p "${BIN%/*}"
cp "$tmp/$NAME" "$BIN.new"
mv -f "$BIN.new" "$BIN"

# The website folder. A service that is already set up keeps the folder it
# uses. A new one gets ROOT, or else "www" in the home of whoever ran sudo, so
# they can upload to it without being root.
owner=${SUDO_USER:-root}
home=$({ getent passwd "$owner" 2>/dev/null || grep "^$owner:" /etc/passwd; } | cut -d: -f6)
if [ -f "$UNIT" ]; then
    site=$(sed -n 's/^Environment="\{0,1\}ROOT=\([^"]*\)"\{0,1\}$/\1/p' "$UNIT" | tail -n 1)
    site=${site:-/root/www}
else
    site=${ROOT:-${home:-/root}/www}
fi
if [ ! -e "$site" ]; then
    mkdir -p "$site"
    printf '<h1>It works</h1>\n<p>Put your website in %s</p>\n' "$site" >"$site/index.html"
    chown -R "$owner:$(id -gn "$owner")" "$site"
fi

if [ ! -d /run/systemd/system ]; then
    say ""
    say "$NAME is installed. This machine does not use systemd, so start it yourself:"
    say "  ROOT=$site $BIN"
    say "After you change your website, make it read the files again:"
    say "  kill -HUP \$(pidof $NAME)    (or kill -USR1)"
    exit 0
fi

# An existing service file is kept, with the settings you added to it. It is
# only pointed at the program installed above, and taught to reload.
if [ -f "$UNIT" ]; then
    sed -i "s|^ExecStart=.*|ExecStart=$BIN|" "$UNIT"
    # systemd fills in $MAINPID, not this script.
    # shellcheck disable=SC2016
    grep -q '^ExecReload=' "$UNIT" ||
        sed -i 's|^ExecStart=.*|&\nExecReload=/bin/kill -USR1 $MAINPID|' "$UNIT"
else
    cat >"$UNIT" <<EOF
[Unit]
Description=$ABOUT
After=network.target

[Service]
ExecStart=$BIN
ExecReload=/bin/kill -USR1 \$MAINPID
Environment="ROOT=$site"
Restart=on-failure
RestartSec=2
LimitNOFILE=1048576
# The server only reads your website and listens on a port, so it gets no
# other rights, and the rest of the system is read-only for it.
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=read-only
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_DAC_READ_SEARCH

[Install]
WantedBy=multi-user.target
EOF
fi
systemctl daemon-reload
systemctl enable "$NAME" >/dev/null 2>&1
systemctl restart "$NAME"
sleep 1
if ! systemctl is-active --quiet "$NAME"; then
    journalctl -u "$NAME" -n 15 --no-pager 2>/dev/null || true
    say ""
    say "The server did not start. The lines above say why."
    say "If port 80 is already in use, another web server has it. Stop that one with"
    say "  sudo systemctl disable --now nginx     (or apache2, or httpd)"
    say "and run this again."
    exit 1
fi

say ""
say "Done. $NAME is running, and starts again after a reboot."
say ""
say "  Your website folder:   $site"
say "  After you change it:   sudo systemctl reload $NAME"
say "  See that it answers:   curl -s http://127.0.0.1/ | head"
say ""
say "Next, put your website in that folder and set up Cloudflare:"
say "  https://github.com/$REPO#step-2--add-your-website-files"
