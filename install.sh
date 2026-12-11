#!/usr/bin/env bash
# install.sh - install or update SysMo with one line, on an Ubuntu PC or an
# NVIDIA Jetson:
#
#   curl -fsSL https://raw.githubusercontent.com/lumigrade/SysMo/main/install.sh | bash
#
# It installs the build tools (asking for your password once), Rust if it is
# missing or too old, downloads SysMo's source to ~/SysMo (or updates it),
# builds and installs it for your user in ~/.local, switches on the top-bar
# gauges and starts SysMo. Run the same line again to update.
#
# Settings, as environment variables before `bash`:
#   SYSMO_DIR=~/src/SysMo    where the source goes (default ~/SysMo)
#   SYSMO_BRANCH=main        which branch to install (default main)
#
# SPDX-License-Identifier: GPL-3.0-or-later

# Everything is inside main(), so a download cut short runs nothing.
main() {
    set -euo pipefail

    local repo="https://github.com/lumigrade/SysMo.git"
    local dir="${SYSMO_DIR:-$HOME/SysMo}"
    local branch="${SYSMO_BRANCH:-main}"
    local log
    log="${TMPDIR:-/tmp}/sysmo-install-$(id -u).log"
    local rust_min="1.90"

    step() { printf '\n\033[1m==> %s\033[0m\n' "$*"; }
    note() { printf '    %s\n' "$*"; }
    fail() {
        printf '\n\033[1;31mSysMo was not installed:\033[0m %s\n' "$*" >&2
        exit 1
    }
    # Run a command quietly; on failure show the end of its output.
    quietly() {
        if ! "$@" >>"$log" 2>&1; then
            tail -n 25 "$log" >&2
            fail "'$*' failed; the full log is in $log"
        fi
    }

    : >"$log"

    # --- Checks ---------------------------------------------------------
    if [ "$(id -u)" -eq 0 ]; then
        fail "run it as your normal user, without sudo: SysMo installs for your user and asks for sudo itself when it needs it."
    fi
    command -v apt-get >/dev/null || fail "this installer needs Ubuntu (or another system with apt)."

    local name="this system"
    if [ -r /etc/os-release ]; then
        # shellcheck disable=SC1091
        name=$(. /etc/os-release && echo "${PRETTY_NAME:-$NAME}")
    fi
    local jetson=false
    if [ -e /etc/nv_tegra_release ] || grep -qs Jetson /proc/device-tree/model; then
        jetson=true
    fi

    step "Installing SysMo on $name ($(uname -m))"
    if [ "$jetson" = true ]; then
        local model
        model=$(tr -d '\0' </proc/device-tree/model 2>/dev/null || echo "NVIDIA Jetson")
        note "Found an $model: SysMo will add its chip temperature, board power,"
        note "NVMe and network gauges, and its built-in GPU."
    fi

    # SysMo's window needs GTK 4.14 and libadwaita 1.5 (Ubuntu 24.04 or newer).
    local gtk
    gtk=$(apt-cache policy libgtk-4-dev 2>/dev/null | awk '/Candidate:/ { print $2 }')
    if [ -z "$gtk" ] || [ "$gtk" = "(none)" ] || ! dpkg --compare-versions "$gtk" ge 4.14; then
        fail "SysMo needs GTK 4.14 or newer, which comes with Ubuntu 24.04 (and JetPack 7 on a Jetson). $name offers ${gtk:-none}."
    fi

    # --- 1. Build tools -------------------------------------------------
    step "1/5 Installing the build tools (asks for your password)"
    local sudo=sudo
    command -v sudo >/dev/null || fail "sudo is not installed."
    local packages=(build-essential cmake curl desktop-file-utils git
        libadwaita-1-dev libdrm-dev libgbm-dev libgtk-4-dev libudev-dev
        meson ninja-build patch pkg-config python3)
    local missing=()
    for package in "${packages[@]}"; do
        dpkg-query -W -f='${Status}' "$package" 2>/dev/null | grep -q "ok installed" ||
            missing+=("$package")
    done
    if [ ${#missing[@]} -eq 0 ]; then
        note "Already installed."
    else
        note "${missing[*]}"
        # Ask for the password on the terminal: stdin is this script.
        $sudo -n true 2>/dev/null || $sudo -v </dev/tty ||
            fail "sudo did not accept the password."
        quietly $sudo apt-get update -q
        quietly $sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y -q "${missing[@]}"
        note "Done."
    fi

    # --- 2. Rust --------------------------------------------------------
    step "2/5 Checking Rust (SysMo needs $rust_min or newer)"
    load_cargo() {
        # shellcheck disable=SC1091
        if [ -f "$HOME/.cargo/env" ]; then . "$HOME/.cargo/env"; fi
    }
    load_cargo
    local rust=""
    command -v rustc >/dev/null && rust=$(rustc --version | awk '{ print $2 }')
    if [ -n "$rust" ] && dpkg --compare-versions "$rust" ge "$rust_min"; then
        note "Rust $rust is fine."
    elif command -v rustup >/dev/null; then
        note "Updating Rust ${rust:-} with rustup..."
        quietly rustup update stable
        quietly rustup default stable
    else
        note "Installing Rust with rustup (for your user only)..."
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs >>"$log.rustup" 2>&1 ||
            fail "could not download Rust's installer from sh.rustup.rs."
        quietly sh "$log.rustup" -y --profile minimal
        rm -f "$log.rustup"
    fi
    load_cargo
    note "$(rustc --version)"

    # --- 3. Source ------------------------------------------------------
    step "3/5 Getting SysMo's source ($branch) in $dir"
    if [ -d "$dir/.git" ]; then
        if ! git -C "$dir" diff --quiet || ! git -C "$dir" diff --cached --quiet; then
            fail "$dir has changes of your own; commit or stash them, or set SYSMO_DIR to another folder."
        fi
        quietly git -C "$dir" fetch origin "$branch"
        quietly git -C "$dir" checkout -B "$branch" "origin/$branch"
        note "Updated to $(git -C "$dir" log -1 --format='%h %s')"
    elif [ -e "$dir" ]; then
        fail "$dir exists but is not a SysMo source folder; set SYSMO_DIR to another folder."
    else
        quietly git clone --branch "$branch" "$repo" "$dir"
        note "Downloaded $(git -C "$dir" log -1 --format='%h %s')"
    fi
    quietly git -C "$dir" submodule update --init --recursive

    # --- 4. Build and install -------------------------------------------
    step "4/5 Building and installing (the first build takes several minutes)"
    cd "$dir"
    if [ ! -f build/build.ninja ]; then
        rm -rf build
        quietly meson setup build --prefix="$HOME/.local" -Dbuildtype=release
    fi
    local started=$SECONDS
    quietly ninja -C build install
    note "Done in $(( (SECONDS - started) / 60 )) min $(( (SECONDS - started) % 60 )) s; installed in ~/.local."

    # --- 5. Gauges and start --------------------------------------------
    step "5/5 Switching on the top-bar gauges and starting SysMo"
    local uuid="sysmo-gauges@sysmo.org"
    local gauges="on at your next login"
    if command -v gnome-extensions >/dev/null &&
        gnome-extensions enable "$uuid" >/dev/null 2>&1; then
        gauges="on"
    elif command -v gsettings >/dev/null &&
        { [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || [ -S "${XDG_RUNTIME_DIR:-/nonexistent}/bus" ]; } &&
        gsettings get org.gnome.shell enabled-extensions >/dev/null 2>&1; then
        # GNOME Shell sees a new extension only when it starts: list it as
        # enabled so it comes on at the next login.
        local enabled
        enabled=$(gsettings get org.gnome.shell enabled-extensions)
        if [[ "$enabled" != *"$uuid"* ]]; then
            if [[ "$enabled" == "@as []" || "$enabled" == "[]" ]]; then
                enabled="['$uuid']"
            else
                enabled="${enabled%]}, '$uuid']"
            fi
            gsettings set org.gnome.shell enabled-extensions "$enabled" || true
        fi
    elif command -v gnome-shell >/dev/null; then
        gauges="installed; switch them on from your desktop with: gnome-extensions enable $uuid"
    else
        gauges="not set up (they need a GNOME desktop)"
    fi
    note "Top-bar gauges: $gauges."

    local started_now=false
    if [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then
        # Replace a running SysMo with the new one.
        pkill -x sysmo 2>/dev/null || true
        local waited=0
        while pgrep -x sysmo >/dev/null && [ $waited -lt 10 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        setsid "$HOME/.local/bin/sysmo" </dev/null >/dev/null 2>&1 &
        started_now=true
    fi

    printf '\n\033[1;32mSysMo is installed.\033[0m\n'
    if [ "$started_now" = true ]; then
        note "It is running now, and starts by itself at every login."
    else
        note "It starts by itself at your next login (or run: ~/.local/bin/sysmo)."
    fi
    if [ "$gauges" = "on at your next login" ]; then
        note "To see the top-bar gauges now: on X11 press Alt+F2, type r, press Enter;"
        note "on Wayland, log out and back in."
    fi
    note "To update later, run the same line again."
}

main "$@"
