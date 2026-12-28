#!/usr/bin/env bash
set -euo pipefail

# Run from the checkout, wherever the script was started from.
cd -- "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")"

echo "================================================================================"
echo "  ⚡ HyperGSR Studio (gpu-recorder-rs) — One-Command Installer"
echo "================================================================================"

# Checked before anything is installed: distro toolchains are often too old for GTK's Rust bindings.
rust_needed="$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' Cargo.toml)"
rust_found="$(rustc --version 2>/dev/null | awk '{print $2}' || true)"
if ! command -v cargo >/dev/null 2>&1 ||
    [ "$(printf '%s\n' "$rust_needed" "$rust_found" | sort -V | head -n1)" != "$rust_needed" ]; then
    echo "HyperGSR needs Rust $rust_needed or newer (found: ${rust_found:-none})." >&2
    echo "Install it from https://rustup.rs, or run 'rustup update stable', then run this again." >&2
    exit 1
fi

if command -v apt-get >/dev/null 2>&1; then
    echo "📦 Detected Debian/Ubuntu/Pop!_OS/COSMIC — checking system dependencies..."
    sudo apt-get update -qq
    sudo apt-get install -y \
        build-essential pkg-config clang ffmpeg \
        libgtk-4-dev libdrm-dev libx11-dev \
        libpipewire-0.3-dev libportal-dev
    if apt-cache show libgtk4-layer-shell-dev >/dev/null 2>&1; then
        sudo apt-get install -y libgtk4-layer-shell-dev
    elif ! pkg-config --exists gtk4-layer-shell-0; then
        # Not packaged before Ubuntu 25.10; build it into /usr/local like CI does.
        echo "📦 libgtk4-layer-shell-dev not in apt — building gtk4-layer-shell v1.3.0 from source..."
        sudo apt-get install -y git meson ninja-build libwayland-dev libwayland-bin wayland-protocols
        gls_dir="$(mktemp -d)"
        trap 'rm -rf -- "$gls_dir"' EXIT
        git clone --depth 1 --branch v1.3.0 https://github.com/wmww/gtk4-layer-shell.git "$gls_dir"
        meson setup "$gls_dir/build" "$gls_dir" \
            -Dexamples=false -Ddocs=false -Dtests=false -Dintrospection=false -Dvapi=false
        ninja -C "$gls_dir/build"
        sudo ninja -C "$gls_dir/build" install
        sudo ldconfig
    fi
elif command -v dnf >/dev/null 2>&1; then
    echo "📦 Detected Fedora — checking system dependencies..."
    sudo dnf install -y \
        gcc clang pkgconf-pkg-config \
        gtk4-devel gtk4-layer-shell-devel libdrm-devel libX11-devel \
        pipewire-devel libportal-devel
    # Asking for "ffmpeg" fails when Fedora's ffmpeg-free is already there.
    command -v ffmpeg >/dev/null 2>&1 || sudo dnf install -y ffmpeg-free
elif command -v pacman >/dev/null 2>&1; then
    echo "📦 Detected Arch Linux — checking system dependencies..."
    sudo pacman -S --needed --noconfirm \
        base-devel clang pkgconf ffmpeg \
        gtk4 gtk4-layer-shell libdrm libx11 pipewire libportal
else
    echo "No apt-get, dnf, or pacman here: install GTK 4, gtk4-layer-shell, libdrm, libX11, PipeWire,"
    echo "libportal (with development files), a C compiler, and FFmpeg yourself if the build fails."
fi

echo "🔨 Compiling native PipeWire + XDG Desktop Portal ScreenCast helper..."
mkdir -p bin
# A variable first, so a missing library stops here with pkg-config's own message.
flags="$(pkg-config --cflags --libs libportal libpipewire-0.3 gio-2.0)"
# shellcheck disable=SC2086
gcc -O2 -Wall src/pw_portal_capture.c -o bin/hypergsr-pw-capture $flags -lpthread

echo "🦀 Building HyperGSR Studio release binary..."
cargo build --release --locked

echo "================================================================================"
echo "✔ Build complete! Launching HyperGSR Dynamic Island Studio..."
echo "  Run anytime with: ./target/release/gpu-recorder-rs"
echo "================================================================================"
exec ./target/release/gpu-recorder-rs
