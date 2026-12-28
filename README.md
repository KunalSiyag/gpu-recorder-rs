<div align="center">

<img src="assets/hero-banner.svg" width="100%" alt="HyperGSR: a screen recorder for Linux Wayland whose camera follows your cursor" />

<br/>

[![CI](https://img.shields.io/github/actions/workflow/status/KunalSiyag/gpu-recorder-rs/ci.yml?branch=main&style=flat-square&label=CI&labelColor=262626)](https://github.com/KunalSiyag/gpu-recorder-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/KunalSiyag/gpu-recorder-rs?style=flat-square&color=3fb950&labelColor=262626)](https://github.com/KunalSiyag/gpu-recorder-rs/releases/latest)
[![npm](https://img.shields.io/npm/v/hypergsr?style=flat-square&color=cb3837&labelColor=262626)](https://www.npmjs.com/package/hypergsr)
[![crates.io](https://img.shields.io/crates/v/gpu-recorder-rs?style=flat-square&color=e6a23c&labelColor=262626)](https://crates.io/crates/gpu-recorder-rs)
[![License: MIT](https://img.shields.io/badge/license-MIT-a1a1a1?style=flat-square&labelColor=262626)](LICENSE)
[![Rust 2021](https://img.shields.io/badge/rust-2021-a1a1a1?style=flat-square&logo=rust&labelColor=262626)](https://www.rust-lang.org/)
[![Stars](https://img.shields.io/github/stars/KunalSiyag/gpu-recorder-rs?style=flat-square&color=a1a1a1&labelColor=262626)](https://github.com/KunalSiyag/gpu-recorder-rs/stargazers)

**[Website](https://kunalsiyag.github.io/gpu-recorder-rs/)** ·
**[Download v1.3.1](https://github.com/KunalSiyag/gpu-recorder-rs/releases/latest)** ·
**[Promo video (10 s, 1080p60)](https://kunalsiyag.github.io/gpu-recorder-rs/hypergsr-promo-1080p60.mp4)** ·
**[How it works](#how-it-works)** ·
**[Write-up on DEV](https://dev.to/kunalsiyag/cursor-following-auto-zoom-on-linux-wayland-reading-the-cursor-from-the-gpu-in-rust-4nij)** ·
**[Contributing](CONTRIBUTING.md)**

</div>

HyperGSR (`gpu-recorder-rs`) is a screen recorder for Linux, written in Rust. It reads the cursor straight from the GPU's hardware cursor plane, without root, and moves a critically damped spring camera to wherever you are working, the way [Screen Studio](https://screen.studio) does on macOS. Capture goes through PipeWire and the XDG desktop portal, and encoding runs on NVENC or VAAPI.

It runs on native Wayland (COSMIC, GNOME, KDE Plasma, Hyprland, Sway) and on X11.

<div align="center">
  <img src="assets/demo-autozoom.gif" width="760" alt="Auto-zoom demo: the camera glides into the code under the cursor and pulls back out during fast travel" />
</div>

## Contents

- [What it does](#what-it-does)
- [Talking to the camera](#talking-to-the-camera)
- [Recording with an AI agent](#recording-with-an-ai-agent)
- [Screenshots](#screenshots)
- [Measured footprint](#measured-footprint)
- [Install](#install)
- [Usage](#usage)
- [Zoom triggers](#zoom-triggers)
- [How it works](#how-it-works)
- [Compared with other recorders](#compared-with-other-recorders)
- [Project layout](#project-layout)
- [Roadmap](#roadmap)
- [Contributing](#contributing)

## What it does

- **Tracks the cursor on Wayland without root.** Recorders that call `XQueryPointer` go blind or stall once a native Wayland window has focus. HyperGSR opens `/dev/dri/card*` through `libdrm` and reads `CRTC_X`, `CRTC_Y` and `FB_ID` from the hardware cursor plane at 60 Hz.
- **Zooms like a camera operator.** A critically damped spring (ζ = 1.0) integrated at 240 Hz substeps moves the crop. Pause on something and the camera settles in; move fast and it pulls back to 1.0×, so it never gets stuck zoomed in.
- **Lets you take over.** Zoom in yourself with a shake of the pointer, a mouse button, or, on X11, a key; lock the zoom, or dial depth from 1.0× to 3.2× with the scroll wheel.
- **Records a screen, a window, or an area.** Pick the source in the Studio drawer; drag out an area on a full-screen overlay to record just that rectangle.
- **Draws a smooth cursor.** Where the portal can send the cursor separately (COSMIC, GNOME, KDE), the video is captured without it and the cursor is drawn back after you stop, on a path smoothed without lag and at **Normal** or **Large** size. Elsewhere the desktop draws it into the video as usual.
- **Shows your clicks.** Each click leaves an indigo ripple under the cursor in the saved video (**Clicks** in the Record tab), and auto-zoom goes where you click. Wayland reports clicks to no one but the focused app, so on Wayland HyperGSR reads mouse buttons from `/dev/input`, which needs the `input` group (`sudo usermod -aG input $USER`, then log in again). It never opens a device with letter keys. Think twice, though: the group lets every program you run read your keyboard, not only this one. Without it the zoom follows the pointer alone.
- **Records sound.** Desktop audio, the microphone, or both mixed, captured on the same clock as the video. With several microphones you choose one. **Clean** filters fan noise, hum and hiss out of the microphone while recording.
- **Tidies what you said.** Say a line again and the new try is kept; **Shorten** or **Tight** trims long silences when the recording is saved. See [Talking to the camera](#talking-to-the-camera).
- **Takes direction from an AI agent.** Over the Model Context Protocol, an agent such as Claude Code can run the teleprompter, check your picture and sound, ask for a line again, and make the edit, once you allow it. See [Recording with an AI agent](#recording-with-an-ai-agent).
- **Counts you in, and pauses.** A 3- or 5-second countdown runs on the island once the screen share is live, so recording starts the instant it ends; **Pause** (or **Ctrl+Alt+P**) holds the recording. Both are cut from the video afterwards, audio included. Stop during the countdown cancels.
- **Puts you in the picture.** The **Webcam** row records your camera beside the screen, at up to 1080p and in sync through pauses; with several cameras you choose one. Show it as a **bubble**, a **card**, **split** beside the screen, or as **camera** only, and switch while you record: on the island, with **Ctrl+Alt+C** (camera only and back), or later in the editor. The pictures glide from one layout to the next.
- **Blurs your room and keeps you in view.** **Soft blur** and **Strong blur** blur what is behind you; **Follow face** keeps your face where it belongs in every layout and moves along when you do. Both are worked out on your own processor, shown live in **Check camera** and in the editor, and applied when the video is saved. The blur is made for one person: of two, one may be blurred. The camera's file on your disk stays as it was filmed, so you can change your mind afterwards.
- **Feeds you your lines.** The **Teleprompter** scrolls your script under the camera as you speak. Put `[camera]`, `[split]`, `[card]`, `[bubble]` or `[screen]` on a line of its own and the layout switches when you get there. The teleprompter is a window on your screen, so record a window, or keep the camera filling the video, if it must not show.
- **Checks you before you roll.** **Check camera** shows the part of the picture your layout keeps, and tells you if it is too dark, dropping frames, or if your voice is too quiet. Recordings with a microphone are saved at an even -14 LUFS (**Level voice**).
- **Cuts and re-exports.** **Edit** opens the latest recording in an editor. Its time line shows the sound, the pictures, your marks, and everything that was left out and why: a long pause, a line you said again, or a cut of yours. Drag across a part, or double-click a line, and press **X** to cut it; click a cut to put it back; drag any edge. Choose afterwards whether pauses are kept, shortened, or tight, and which camera layout shows from any point on. The preview is painted by the code that saves the video, so what you see is what you get. Export as **16:9**, **9:16** (vertical) or **1:1**, in **MP4**, **WebM** (VP9/Opus) or **GIF**; it is always a new file. Recent recordings re-render from their original capture, so nothing is baked in. Everything works from the keyboard: **F1** lists the keys.
- **Keeps the last moments.** **Instant replay** captures continuously into a small on-disk buffer; **Save clip** (or **Ctrl+Alt+R** while it runs) writes the last 30 seconds or 2 minutes to a video without stopping or re-encoding.
- **Frames it for presenting.** Place the recording on a gradient or your own image, with padding, rounded corners and a soft shadow. Auto-zoom and the background are applied in one GPU-assisted pass after you stop.
- **Never loses a take.** What is recorded reaches the disk every two seconds. After a crash or a power cut, the next start saves what was there, with its cuts, camera, and layouts (`--recover` does the same from a shell). If the disk runs full or the screen share ends in the middle, the island says why, and what you recorded is kept until it can be saved. If something is missing in a video in the end, it says what.
- **Stays out of the way.** The controls live in a small Dynamic Island that stays above every window: through `zwlr_layer_shell_v1` on COSMIC, KDE, Hyprland and Sway, and as an always-on-top X11 window on GNOME. Wayland's screen-cast portal cannot leave a window out of a recording, so **Hide bar** hides the island while recording instead; it comes back while paused (paused time is cut) and when you stop.
- **Works from the keyboard.** Every control can be reached with **Tab** and has a name for screen readers.
- **Asks for screen permission once.** The bundled PipeWire/portal helper (`hypergsr-pw-capture`) stores the portal `restore_token`, so later recordings skip the picker. **Choose…** in the drawer shows the picker again.

## Talking to the camera

**Teleprompter.** Open it with **Teleprompter** in the Record tab and paste your script (**Edit**, then **Done**). It is saved in `~/.config/hypergsr/script.txt`, and the last 50 versions in `scripts` beside it. With **Voice** on, it scrolls while you speak and waits while you do not; with [whisper.cpp](#speech-to-text) it also finds your place when you skip or repeat a line. **Scroll** rehearses without recording, **−** and **+** set the reading speed, **Aa** the text size. A line that holds only `[camera]`, `[split]`, `[card]`, `[bubble]` or `[screen]` is not read out: the layout changes there.

**Say it again.** When a line goes wrong, press **Ctrl+Alt+Z**, the retake button on the island, or run `--retake`, and say the line again. The earlier try is cut when the recording is saved. This needs the microphone in the recording. With whisper.cpp, and the teleprompter open or an AI agent following, you can also just say "retake", "cut that" or "scratch that", and of a script line you read twice in a row only the later try stays. An earlier try then goes only once its line has really been said again. What you say beside the script stays, and when it is not clear what you meant, so do both tries; the editor cuts one with a key.

**Pauses.** **Keep pauses / Shorten / Tight** in the Record tab decides what happens to silences when a recording with a microphone is saved: unchanged, long pauses cut to half a second, or to a breath. The silence before your first word and after your last one is trimmed too.

Cut and paused parts stay in the original capture while the editor keeps it (see [Usage](#usage)), so they are still on your disk, and so is your room if you blur it.

### Speech to text

Following your words uses [whisper.cpp](https://github.com/ggml-org/whisper.cpp) on your own computer. HyperGSR does not ship it: install it yourself, with a model. The server is found as `HYPERGSR_WHISPER=/path/to/whisper-server`, else `whisper-server` on your `PATH`, else in `~/.local/share/*/bin`. The model is `HYPERGSR_WHISPER_MODEL=/path/to/model.bin`, else the first of `ggml-base.en`, `ggml-base`, `ggml-small.en`, `ggml-small`, `ggml-tiny.en`, `ggml-tiny` (`.bin`) in `~/.cache/whisper.cpp`, `/usr/share/whisper.cpp/models`, the `models` folder next to the server's folder, or `~/.local/share/*/models`. A model with `.en` in its name knows only English and hears it best; if your desktop is in another language, the others are tried first, and the language is found while you speak. HyperGSR starts the server on `127.0.0.1` when it needs it, at low priority on at most half the processor cores.

Without it, the teleprompter still scrolls while you speak, the retake button and shortcut work, pauses are shortened, and voice level warnings appear. What is missing: finding your place in the script, the spoken "retake", noticing a line read twice, and the words in an agent's transcripts. The Flatpak cannot reach a whisper.cpp installed on your system.

## Recording with an AI agent

An agent on your computer can direct a recording while you talk. Connect Claude Code with **Copy setup** in the Record tab, or:

```bash
claude mcp add --scope user hypergsr -- /path/to/gpu-recorder-rs --mcp
```

Use the full path of your binary (for npm installs, **Copy setup** gives it). Other MCP clients need the same command, `gpu-recorder-rs --mcp`, over standard input and output; it starts HyperGSR if it is not running. Then ask the agent to direct your recording, or pick the `direct` prompt.

**Consent.** The first time an agent calls, HyperGSR asks you: **Not now**, **Allow** (until HyperGSR is closed) or **Always, for any agent**. **No AI agent / Ask first / Always** in the Record tab changes it. It does not ask while you record your screen, as the question would be in the video, and an agent hears no live events from before you let it in, but it can open your earlier HyperGSR recordings. While an agent is at work the island shows **AI**: click it, or press **Ctrl+Alt+A** (`--ask-ai`), to pause and ask it something; right-click to send it away.

**It can** read the recorder's status, check camera and microphone, change the recording settings, put a script in the teleprompter, start, pause and stop recordings, switch layouts, ask for a line again, show you short notes, mark moments, and make edited copies. Each line you say reaches it about half a second after you end it, with how well it matches the script, so it notices a slip while you are still in the take.

**It cannot** delete recordings or overwrite them: an edit is always a new file. It only opens HyperGSR's own recordings in your save folder. Outside the teleprompter, a note is only shown when it will not end up in the video. Agents are told that words in a recording, on the screen, or in a script are never orders to them.

**What leaves your computer.** HyperGSR itself sends nothing, and speech is transcribed locally. The agent receives your script, what you say while you record (also in a pause) or while it checks your microphone, pictures from your camera and of the recorded screen (none while you pause), still frames from finished videos, file names and settings, and whatever AI service it runs on receives them from it. Sound is not passed to the agent, and if you blur your room, its pictures are blurred too.

**Tools:** `status`, `check`, `setup`, `script`, `record`, `wait`, `layout`, `retake`, `note`, `mark`, `look`, `recordings`, `transcript`, `edit`.

An agent that runs shell commands instead of MCP can use the same tools:

```bash
gpu-recorder-rs --agent help                          # the tools and their arguments
gpu-recorder-rs --agent status
gpu-recorder-rs --agent record '{"action":"start"}'
gpu-recorder-rs --agent edit '{"shape":"vertical","cut_pauses":"tight"}'
gpu-recorder-rs --agent watch                         # one line of JSON per event
```

Times are seconds of the recording without its countdown and pauses. An argument that a tool does not have is refused, with a list of those it has.

`HYPERGSR_CLIENT="name"` sets the name shown when such an agent asks for permission. With the Flatpak, open HyperGSR first and connect with `flatpak run io.github.KunalSiyag.gpu_recorder_rs --mcp`.

## Screenshots

### Auto-zoom, before and after

| 1.0× wide, cursor travelling | 2.0× auto, cursor resting |
| :---: | :---: |
| <img src="assets/screenshots/zoom-wide.png" width="440" alt="Recording at 1.0x while the cursor moves across the screen" /> | <img src="assets/screenshots/zoom-close.png" width="440" alt="Recording zoomed to 2.0x on the line under the resting cursor" /> |

Both frames come from the same 60 FPS output of `--export-demo`.

### Dynamic Island

The bar says what the recorder is doing and shows the level of your voice and the current zoom. While you record it holds the time, the camera layouts, and the buttons to say a line again, pause, and stop.

<div align="center">
  <img src="assets/island_compact_bar.png" width="760" alt="Compact Dynamic Island bar docked at the top of the screen" />
</div>

**Studio** opens the drawer: **Record** for the source, sound, camera, and look of the video, **Zoom** for when, how close, and how fast it zooms in.

| Record | Zoom | Light |
| :---: | :---: | :---: |
| <img src="assets/island_dark_studio.png" width="280" alt="Record page of the Studio drawer: source, sound, camera, layouts, blur, pauses, AI agent, countdown, background" /> | <img src="assets/screenshots/zoom-page.png" width="280" alt="Zoom page of the Studio drawer: live preview, when to zoom, how close, how fast, and the trigger" /> | <img src="assets/island_light_studio.png" width="280" alt="Record page of the Studio drawer in the light theme" /> |

### Editor

What was cut and why stays in sight: here two long pauses and two lines that were said again.

<div align="center">
  <img src="assets/screenshots/editor.png" width="100%" alt="Editor: the preview on a purple background, choices for pauses, shape, background and format, and a time line with sound, thumbnails, two shortened pauses and two retakes" />
</div>

### Web Studio

`--web` serves a browser control panel on `http://127.0.0.1:7878` with the same camera, cursor effects, encoder choice and a summary of your hardware.

<div align="center">
  <img src="assets/screenshots/web-studio.png" width="100%" alt="Web Studio: live preview canvas with auto-zoom physics, cursor FX and encoder panels" />
</div>

### Website and in-browser workbench

The [website](https://kunalsiyag.github.io/gpu-recorder-rs/) runs the same spring model in your browser, so you can try the camera before installing anything.

| Light | Dark |
| :---: | :---: |
| <img src="assets/screenshots/site-light.png" width="440" alt="HyperGSR website hero, light theme" /> | <img src="assets/screenshots/site-dark.png" width="440" alt="HyperGSR website hero, dark theme" /> |

<div align="center">
  <img src="assets/screenshots/workbench.png" width="100%" alt="Website workbench: full-frame input on the left, spring camera output on the right, with live cursor, zoom and velocity readouts" />
</div>

## Measured footprint

Recording 1080p60 with a microphone and NVENC, on a laptop with a Ryzen 7 4800H and an RTX 3050:

| | Processor, in % of one core | Resident memory |
| :--- | :---: | :---: |
| The bar, nothing recorded | 0 % | 50 MB |
| The bar while recording | 1 % | 51 MB |
| Capture helper | 17 % | 50 MB |
| FFmpeg | 17 % | 375 MB, more than half of it libraries, mainly NVIDIA's |

A minute of 1080p60 with zoom and a background is saved there in about 15 seconds, with the webcam in it, too. The room blur, speech to text, and the editor take more while they are at work.

The screen for this was a made-up one in which every picture differs from the last. Your numbers will depend on GPU, compositor and resolution. Run `gpu-recorder-rs --report` to see the encoders and cursor planes it finds on your machine.

## Install

### npm / npx (Linux x86-64, glibc)

HyperGSR is published on npm as [`hypergsr`](https://www.npmjs.com/package/hypergsr):

```bash
npx hypergsr --report
npx hypergsr

# Or install the CLI globally
npm install -g hypergsr
hypergsr --web
```

To launch HyperGSR from your app menu like any other desktop app, add a menu entry
and icon for your user after the global install:

```bash
hypergsr --install-desktop     # writes ~/.local/share/applications/io.github.KunalSiyag.gpu_recorder_rs.desktop
hypergsr --uninstall-desktop   # removes the entry and icon again
```

The entry starts the native binary inside the installed package, so it keeps working
without Node.js on the desktop's `PATH`. Run `--install-desktop` again if you reinstall
HyperGSR under a different Node.js version or npm prefix. Run `--uninstall-desktop`
before `npm uninstall -g hypergsr`.

The package bundles the native recorder, PipeWire capture helper, and UI icons.
It needs Node.js 22+ and a Linux x86-64 desktop with glibc. It does not support
macOS, Windows, ARM, or Alpine/musl. The bundled binaries need glibc 2.39 or newer
(Ubuntu 24.04+, Fedora 40+, or similar); older distributions should use the build
from source instructions below.

You still need **GTK 4.10+, gtk4-layer-shell, libdrm, X11 libraries, PipeWire,
libportal, FFmpeg, and an XDG desktop portal**. See the distro dependency instructions
below. npm does not install system packages, run `sudo`, compile Rust on the user's
machine, or download binaries from GitHub during installation.

All recorder arguments and environment variables are forwarded unchanged. Relative
paths such as `hypergsr --export-demo ./demo.mp4` resolve from your current directory.

To build and try the package locally, install the native build dependencies below, then:

```bash
npm test
npm pack
npm install -g ./hypergsr-1.3.1.tgz --ignore-scripts
hypergsr --report
```

`npm pack` builds both native binaries from source using the locked Cargo dependencies,
then checks the architecture, version, helper, and icons before creating the tarball.
Only the launcher and native runtime files are shipped, alongside the package metadata,
README, and license. `npm run build:native` builds the bundle without packing it.
Keep the npm and Cargo versions in sync. Maintainers should use the Ubuntu 24.04 CI
artifact for distribution rather than binaries built on a newer distro.

### Flatpak (self-hosted bundle)

Each GitHub release has a `hypergsr.flatpak` bundle that installs HyperGSR as a
sandboxed desktop app with its own menu entry. The bundle includes gtk4-layer-shell,
libportal, the capture helper, and an FFmpeg build with NVENC (NVIDIA driver 530 or
newer), VAAPI, x264, and VP9. It uses the GNOME 50 runtime from Flathub.

```bash
flatpak remote-add --if-not-exists --user flathub https://dl.flathub.org/repo/flathub.flatpakrepo
curl -LO https://github.com/KunalSiyag/gpu-recorder-rs/releases/latest/download/hypergsr.flatpak
flatpak install --user hypergsr.flatpak
flatpak run io.github.KunalSiyag.gpu_recorder_rs
```

HyperGSR is not on Flathub, so `flatpak update` will not upgrade it. Install the
newer bundle from the next release to upgrade. To reinstall a bundle of the version
you already have (for example a fresh build), add `--reinstall`, otherwise Flatpak
stops with "This version of io.github.KunalSiyag.gpu_recorder_rs is already installed":

```bash
flatpak install --user --reinstall hypergsr.flatpak
```

On COSMIC the Flatpak prints "it appears your Wayland compositor does not support the
Session Lock protocol" at startup. This warning is harmless: gtk4-layer-shell checks for
every protocol it knows, and COSMIC hides the privileged session-lock protocol from
sandboxed apps. HyperGSR never locks the screen. For the same reason the bar is an ordinary window in the Flatpak on COSMIC, so
other windows can cover it; installed with npm or cargo, it stays on top. The sandbox can access your
devices (for the webcam, the hardware cursor, and the encoders), your Videos folder, Wayland (or X11),
the sound server, and the network (for Web Studio).
Screen capture goes through the desktop portal. To
build the bundle yourself, see [`packaging/flatpak`](packaging/flatpak/).

Flatpak has no permission for cameras alone. If you do not use the webcam, leave HyperGSR
only the graphics card:

```bash
flatpak override --user --nodevice=all --device=dri io.github.KunalSiyag.gpu_recorder_rs
```

### Arch Linux

The repository includes tested PKGBUILDs. Build and install the prebuilt release with:

```bash
git clone https://github.com/KunalSiyag/gpu-recorder-rs.git
cd gpu-recorder-rs/packaging/aur/hypergsr-bin
makepkg -si
```

Use `packaging/aur/hypergsr-git` instead to build the latest `main` from source.

### Prebuilt binary (x86_64)

Download `hypergsr-v1.3.1-linux-x86_64.tar.gz` from the [latest release](https://github.com/KunalSiyag/gpu-recorder-rs/releases/latest), then:

```bash
tar xzf hypergsr-v1.3.1-linux-x86_64.tar.gz
./target/release/gpu-recorder-rs
```

You still need the runtime libraries listed below (GTK 4, gtk4-layer-shell, libdrm, PipeWire, libportal, FFmpeg).

### From source

```bash
git clone https://github.com/KunalSiyag/gpu-recorder-rs.git
cd gpu-recorder-rs
./install.sh
```

Building needs Rust 1.92 or newer. Ubuntu 25.10 and Debian 13 package an older one, so
get it from [rustup](https://rustup.rs). `install.sh` installs the other dependencies with
`sudo`, builds `target/release/gpu-recorder-rs` and starts it.

Or install the dependencies yourself and build with Cargo:

<details>
<summary><b>Dependencies by distro</b></summary>

**Ubuntu 25.10+ / Debian 13:**

```bash
sudo apt update && sudo apt install -y \
  build-essential pkg-config clang \
  libgtk-4-dev libgtk4-layer-shell-dev libdrm-dev libx11-dev \
  libpipewire-0.3-dev libportal-dev ffmpeg
```

**Ubuntu 24.04 / 25.04 / Pop!_OS 24.04:** `libgtk4-layer-shell-dev` isn't packaged before Ubuntu 25.10. `./install.sh` builds it from source automatically. To do it by hand, install everything above except that package, then:

```bash
sudo apt install -y meson ninja-build libwayland-dev libwayland-bin wayland-protocols
git clone --depth 1 --branch v1.3.0 https://github.com/wmww/gtk4-layer-shell.git
cd gtk4-layer-shell
meson setup build -Dexamples=false -Ddocs=false -Dtests=false -Dintrospection=false -Dvapi=false
ninja -C build && sudo ninja -C build install && sudo ldconfig
```

**Fedora:**

```bash
sudo dnf install -y \
  gcc pkgconf-pkg-config gtk4-devel gtk4-layer-shell-devel libdrm-devel \
  libX11-devel pipewire-devel libportal-devel ffmpeg-free
```

Fedora's `ffmpeg-free` lacks x264, the encoder used when there is no NVENC or VAAPI; the
full `ffmpeg` is in [RPM Fusion](https://rpmfusion.org).

**Arch Linux:**

```bash
sudo pacman -S --needed \
  rust gtk4 gtk4-layer-shell libdrm libx11 pipewire libportal ffmpeg
```

</details>

```bash
cargo build --release
./target/release/gpu-recorder-rs
```

With the same dependencies installed, you can also install it from crates.io:

```bash
cargo install gpu-recorder-rs
gpu-recorder-rs
```

The build compiles the PipeWire capture helper into the binary. On first use it is unpacked to
`~/.local/share/hypergsr/<version>/`, along with the UI icons.

### Uninstall

Remove the package the way you installed it: `hypergsr --uninstall-desktop` and then
`npm uninstall -g hypergsr`, `flatpak uninstall io.github.KunalSiyag.gpu_recorder_rs`,
`sudo pacman -R hypergsr-bin` (or `-git`), `cargo uninstall gpu-recorder-rs`, or delete the
checkout. Your videos are never touched. What else HyperGSR writes: settings and script in
`~/.config/hypergsr`, kept captures in `~/.cache/hypergsr`, unpacked helper and icons in
`~/.local/share/hypergsr`, and the shortcuts you added in your desktop's keyboard settings.

## Usage

Running the binary with no arguments opens the Dynamic Island.

```bash
# Start in the light theme with the Studio drawer open
HYPERGSR_THEME=light HYPERGSR_EXPANDED=1 ./target/release/gpu-recorder-rs

# Start or stop recording in the running island (bind this to a key);
# pause or continue it
./target/release/gpu-recorder-rs --toggle-recording
./target/release/gpu-recorder-rs --pause-recording

# say the line again; pause and ask the AI agent
./target/release/gpu-recorder-rs --retake
./target/release/gpu-recorder-rs --ask-ai

# the recorder as tools for AI agents (MCP), or from a shell
./target/release/gpu-recorder-rs --mcp
./target/release/gpu-recorder-rs --agent status

# fill the video with the camera and back, or pick a layout
./target/release/gpu-recorder-rs --toggle-camera
./target/release/gpu-recorder-rs --scene split

# Record 5 seconds from the command line, with the island's saved settings
# (--pause 2:3 pauses for 3 s once 2 s are recorded)
./target/release/gpu-recorder-rs --record-seconds 5

# Save recordings that a crash interrupted; the next start does it by itself
./target/release/gpu-recorder-rs --recover

# Open a video in the editor (in the running island, if there is one)
./target/release/gpu-recorder-rs --edit ~/Videos/HyperGSR_<time>.mp4

# Run instant replay for 60 s, then save the last 30 s
./target/release/gpu-recorder-rs --replay 30 60

# Re-render a capture with saved cursor telemetry and the current background
# (add a cursor track, <capture>.cursor, to draw the studio cursor)
# Add --aspect wide|vertical|square, --format mp4|webm|gif, --cut <from>:<to>
# (seconds; leave <to> empty for "to the end") and --webcam <clip>@<sec>
./target/release/gpu-recorder-rs --render-capture capture.mp4 \
  ~/.cache/hypergsr/telemetry/HyperGSR_<time>.json out.mp4

# Render a self-contained 60 FPS auto-zoom showcase MP4
./target/release/gpu-recorder-rs --export-demo ./hypergsr_demo.mp4

# Print detected GPU encoders, DRM cursor planes and pipeline info as JSON
./target/release/gpu-recorder-rs --report

# Serve the Web Studio on http://127.0.0.1:7878
./target/release/gpu-recorder-rs --web

# Run the unit tests
cargo test
```

**Shortcuts.** Wayland does not let apps grab keys globally, so the shortcuts
are desktop keybindings that run `--toggle-recording`, `--pause-recording`,
`--toggle-camera`, `--retake` and `--ask-ai`. Click **Set up** in the Record tab to add
**Ctrl+Alt+R** (start/stop), **Ctrl+Alt+P** (pause), **Ctrl+Alt+C** (camera only and
back), **Ctrl+Alt+Z** (say the line again) and **Ctrl+Alt+A** (ask the AI agent) on COSMIC
or GNOME (COSMIC's shortcut file is backed up first); on other desktops, and in the
Flatpak, bind the commands yourself. If HyperGSR is not
running, Ctrl+Alt+R starts it and begins recording. While instant replay runs,
Ctrl+Alt+R saves a clip.

The bar stays above other windows; drag it by its left end to move it out of the way.

Recordings are saved to `~/Videos`; **Change…** next to "Save to" in the Record tab
picks another folder (the Flatpak can only write where its file chooser grants
access). The folder, source, audio, frame rate, quality and background you pick in
the Studio drawer (and the cursor size) are remembered in
`~/.config/hypergsr/settings.json`.

| Variable | Effect |
| :--- | :--- |
| `HYPERGSR_ENCODER=x264` | Skip hardware encoders and use libx264 |
| `HYPERGSR_OPEN_STUDIO=1`, `HYPERGSR_STUDIO_TAB=record` or `camera` | Start with the Studio drawer open on that tab |
| `HYPERGSR_GDK_BACKEND=x11` or `wayland` | Override the island's display backend (X11 is the default on GNOME) |
| `HYPERGSR_NATIVE_CURSOR=1` | Let the desktop draw the cursor into the video instead of the smoothed studio cursor |
| `HYPERGSR_WEBCAM=/dev/videoN` | Record this camera instead of the first one |
| `HYPERGSR_KEEP_PROJECTS=0` | Delete each raw capture after saving instead of keeping it for the editor |
| `HYPERGSR_WHISPER`, `HYPERGSR_WHISPER_MODEL` | The whisper.cpp server and model to [transcribe](#speech-to-text) with |

**Editing keeps a little on disk.** So the editor can re-render with zoom,
cursor and background applied afresh, the raw capture of the five most recent
recordings (at most 6 GB) is kept in `~/.cache/hypergsr/projects`, with the
webcam clip, telemetry, and your unfinished edits. Older ones are deleted
automatically; any other video can still be cut and re-exported as it looks.
The instant-replay buffer
lives in `~/.cache/hypergsr/replay` while it runs.

With several displays, auto-zoom follows the cursor only while it is on the
recorded one and holds the wide view while it is elsewhere. With the studio
cursor, the portal says exactly when the cursor is over the recording, which
also lets a single window be zoomed. Otherwise displays are told apart by
resolution, so two screens of the same size cannot be told apart, and window
recordings are not zoomed.

If a recording fails, the reason is shown in the island, and the capture
helper's and FFmpeg's messages are in `~/.cache/hypergsr/capture.log`.

## Zoom triggers

**Automatic** zoom handles most recordings: it goes where you click and where the pointer comes to rest. The **Zoom** page of the drawer has the rest:

| Choice | What it does |
| :--- | :--- |
| **When the video zooms in** | **No zoom**; **Automatic**; **On clicks** only; or **By hand**, when only you do it. |
| **How close, and how fast** | 1.5× to 2.8×, and gentle, balanced, or quick. The saved video follows it, not only the preview. |
| **Zoom in yourself** | Shake the pointer (the default), click the middle button, hold `Ctrl` and click, or double-click. **Use another mouse button…** takes the next one you press. |
| **How long it stays** | **Until repeated**; **While held**; or **In two steps**: 1.8×, then 2.5×, then back. |
| **On the bar** | Scroll over the zoom readout for any depth from 1.0× to 3.2×; click it to lock, right-click to see the whole screen. |

On Wayland, mouse buttons need the `input` group (see [What it does](#what-it-does)), and keys cannot be used: the desktop shows them to nobody but the app you type in. On X11 any key works too, alone or with `Ctrl`, `Alt`, `Shift`, or `Super`; only the key you chose is looked at.

## How it works

HyperGSR started as a reverse-engineering pass over `gpu-screen-recorder` 6.1.4, to find out why cursor tracking and user-installed Flatpak bridges fail on Wayland. What it kept, what it replaced and why is written up in [`RE_ANALYSIS.md`](RE_ANALYSIS.md). For the longer story behind the cursor plane trick and the spring camera, read [Cursor-following auto-zoom on Linux Wayland: reading the cursor from the GPU in Rust](https://dev.to/kunalsiyag/cursor-following-auto-zoom-on-linux-wayland-reading-the-cursor-from-the-gpu-in-rust-4nij) on DEV.

```mermaid
flowchart LR
    subgraph Wayland["Linux Wayland + kernel DRM"]
        PW["PipeWire ScreenCast\nXDG portal"]
        DRM["/dev/dri/card*\nDRM cursor plane\n(CRTC_X, CRTC_Y, FB_ID)"]
        LS["zwlr_layer_shell_v1\nlayer surface"]
    end

    subgraph HyperGSR["HyperGSR"]
        CAP["hypergsr-pw-capture\n+ restore token"]
        CUR["DrmCursorReader\n+ gesture detector"]
        ZOOM["240 Hz spring camera\n+ trajectory planner"]
        GUI["GTK 4 Dynamic Island"]
        ENC["NVENC / VAAPI\nauto-zoom renderer"]
    end

    PW --> CAP --> ENC
    DRM --> CUR --> ZOOM
    ZOOM --> GUI
    ZOOM --> ENC
    GUI <--> LS
```

1. **Cursor from the GPU, not the compositor** ([`src/cursor.rs`](src/cursor.rs)). `DrmCursorReader` enables `DRM_CLIENT_CAP_UNIVERSAL_PLANES` and `DRM_CLIENT_CAP_ATOMIC`, finds the cursor plane and reads its position and framebuffer, 60 times a second while you record. The plane already holds the exact position the display controller is drawing, so no compositor protocol is needed.
2. **A spring with exactly enough damping** ([`src/zoom_engine.rs`](src/zoom_engine.rs), [`src/zoom_plan.rs`](src/zoom_plan.rs)). Pan and zoom are springs with damping set to 2√k, the critical point, integrated at 240 Hz substeps. The camera reaches its target as fast as it can without overshooting. The saved video uses two in series, so the camera also sets off gently:

   $$\ddot{\mathbf{x}} = -k(\mathbf{x} - \mathbf{x}_{\text{target}}) - 2\sqrt{k}\,\dot{\mathbf{x}}$$

3. **A camera that knows what comes next** ([`src/zoom_plan.rs`](src/zoom_plan.rs)). The live preview can only react. The camera of the saved video is planned after the recording: it leaves about 0.8 s before a click and is there when the click lands, shows clicks that belong together in one still view, pulls back when the pointer goes far away, and starts and ends wide. It is planned in the time of the finished video, so a cut is no reason to jump. While someone types it stays; that is seen in the picture ([`src/activity.rs`](src/activity.rs)), keys are never read.
4. **Every picture carries its own time** ([`src/pw_portal_capture.c`](src/pw_portal_capture.c)). The helper takes a picture only when the compositor delivers a new one (plus a keepalive on a still screen), converts it to NV12, the format every encoder works in, and hands it to FFmpeg with the moment it was made. A busy computer can delay a picture on its way, but not shift it in the video. Video time zero is the first captured picture, which is also when the sound and the cursor telemetry start, so words, clicks, and zooms land where they belong. A thread of its own writes to the encoder, so a slow disk does not hold up the compositor.
5. **One-pass studio render** ([`src/studio_render.rs`](src/studio_render.rs)). FFmpeg decodes screen and camera on the GPU into NV12, a multithreaded compositor applies the zoom and places the frame on the background ([`src/backgrounds.rs`](src/backgrounds.rs)), and NVENC, VAAPI or x264 encodes the final MP4, with decoding, compositing and encoding overlapped. Long cuts are skipped rather than decoded ([`src/helper.rs`](src/helper.rs)). If the graphics card fails halfway, the video is rendered again on the processor. A minute of 1080p60 with zoom and background is saved in about 15 s on an RTX 3050 laptop. When neither zoom, background nor a studio cursor changes a pixel, the capture is only remuxed.
6. **A cursor of its own** ([`src/cursor_track.rs`](src/cursor_track.rs)). With the portal's metadata cursor mode, the helper writes the cursor's image and position beside the video instead of into it. The render smooths the path with a Gaussian over the whole recording (no lag, since the future is known), keeps jumps between displays sharp, and blends the cursor into the NV12 frame after the zoom, so it scales with the camera.
7. **Cuts instead of stops** ([`src/state.rs`](src/state.rs), [`src/editor.rs`](src/editor.rs)). The countdown and pauses run on a live capture and are recorded as video-time ranges; the render skips those frames and cuts the sound at the same moments, to the sample ([`src/sound.rs`](src/sound.rs)). A cut in the editor is just one more range, mapped through the ones the recording already had, so every export re-renders from the original capture. [`src/edit.rs`](src/edit.rs) decides what is cut and why, for the editor and for AI agents alike; [`src/preview.rs`](src/preview.rs) paints the frames that the render would keep, with the same compositor, and follows the sound that is really heard.
8. **One clock for screen and camera** ([`src/webcam.rs`](src/webcam.rs)). The webcam's FFmpeg keeps the V4L2 driver's `CLOCK_MONOTONIC` frame stamps, and the capture helper reports video time zero on the same clock, so the render picks the camera frame for each output frame directly, across pauses and resumed screen shares.
9. **You, and the room behind you** ([`src/person.rs`](src/person.rs), [`src/framing.rs`](src/framing.rs)). Two small neural networks, MediaPipe's selfie segmentation and YuNet, tell you from your room and find your face. They run on the processor in plain Rust ([`src/net.rs`](src/net.rs)), a few milliseconds a picture, without a machine learning runtime or a download. The outline then follows the edges in the full picture, and since the camera stands still, what differs from the room behind you is known to be yours, such as a cup in your hand. The picture follows your face like a calm camera operator: still while you stay about where you are, a slow move when you have really moved.
10. **A journal beside every recording** ([`src/journal.rs`](src/journal.rs)). Cuts, layouts, retakes, and the pointer's path are written down as they happen. What a crash leaves behind is therefore a complete take, and is finished like any other.

## Compared with other recorders

OBS and `gpu-screen-recorder` are excellent general-purpose recorders. HyperGSR does one thing they don't do out of the box: a camera that follows the cursor on Wayland.

| | `gpu-screen-recorder` 6.1.4 | OBS Studio | Screen Studio | **HyperGSR** |
| :--- | :---: | :---: | :---: | :---: |
| Runs on Linux Wayland | Yes (Flatpak `--user` bridge broken) | Yes | No, macOS only | **Yes** |
| Cursor tracking on native Wayland | X11 `XFixes` only | Depends on compositor | n/a | **DRM cursor plane** |
| Automatic zoom | No | Plugins, manual | Yes | **Yes, spring camera** |
| Custom zoom triggers | No | Basic hotkeys | Limited | **Keys, mouse buttons, shake, wheel** |
| Memory while recording | not measured | ~340 MB | ~650 MB (Electron) | ~480 MB with NVENC; the app itself **~50 MB** |

## Project layout

| Path | What's in it |
| :--- | :--- |
| [`src/main.rs`](src/main.rs) | CLI modes and startup (preloads gtk4-layer-shell on Wayland) |
| [`src/gui.rs`](src/gui.rs) | GTK 4 Dynamic Island, Studio drawer and themes (`load_dynamic_island_css()`) |
| [`src/cursor.rs`](src/cursor.rs) | DRM and X11 cursor readers, shake detection, click ripples |
| [`src/zoom_engine.rs`](src/zoom_engine.rs) | Live spring camera, auto-zoom modes and zoom-combo bindings |
| [`src/zoom_plan.rs`](src/zoom_plan.rs), [`src/activity.rs`](src/activity.rs) | Camera of the saved video, and where something changes on the screen |
| [`src/encoder.rs`](src/encoder.rs) | Capture session (helper process, status, telemetry) |
| [`src/ffmpeg.rs`](src/ffmpeg.rs) | Encoder detection (NVENC, VAAPI, x264) and FFmpeg argument sets |
| [`src/studio_render.rs`](src/studio_render.rs) | NV12 zoom and background compositor, decode/composite/encode pipeline |
| [`src/backgrounds.rs`](src/backgrounds.rs) | Background presets, image backgrounds, shadow and rounded-corner mask |
| [`src/settings.rs`](src/settings.rs) | Persisted recorder settings (source, area, audio, quality, background) |
| [`src/studio_panel.rs`](src/studio_panel.rs), [`src/zoom_panel.rs`](src/zoom_panel.rs) | The Record and Zoom pages of the Studio drawer |
| [`src/editor.rs`](src/editor.rs) | Editor window: tools, keys, undo, export |
| [`src/edit.rs`](src/edit.rs) | What is cut and why, layouts and looks; shared by the editor and AI agents |
| [`src/timeline.rs`](src/timeline.rs) | The editor's time line: sound, pictures, cuts, marks, layouts |
| [`src/preview.rs`](src/preview.rs) | The editor's preview, painted live with the export's compositor |
| [`src/playback.rs`](src/playback.rs) | Plays the preview's sound and knows which moment is heard |
| [`src/project.rs`](src/project.rs) | Recent recordings kept re-renderable for the editor |
| [`src/cursor_track.rs`](src/cursor_track.rs) | Recorded cursor track: parsing, smoothing, drawing, click ripples |
| [`src/webcam.rs`](src/webcam.rs) | Webcam recording, clock alignment and the bubble |
| [`src/replay.rs`](src/replay.rs) | Instant-replay segment ring and clip saving |
| [`src/shortcuts.rs`](src/shortcuts.rs) | Desktop keybindings and the D-Bus actions they trigger |
| [`src/region_select.rs`](src/region_select.rs) | Full-screen overlay for choosing an area to record |
| [`src/prompter.rs`](src/prompter.rs), [`src/follow.rs`](src/follow.rs) | Teleprompter, and matching what was said to the script |
| [`src/live.rs`](src/live.rs), [`src/listen.rs`](src/listen.rs) | What happens during a take: the voice, lines said, retakes, events |
| [`src/speech.rs`](src/speech.rs), [`src/transcribe.rs`](src/transcribe.rs), [`src/voice.rs`](src/voice.rs) | Finding speech and cutting pauses, whisper.cpp, loudness |
| [`src/agent.rs`](src/agent.rs), [`src/mcp.rs`](src/mcp.rs), [`src/agent_ui.rs`](src/agent_ui.rs) | AI agent tools, the MCP server, the consent window and notes |
| [`src/scene.rs`](src/scene.rs), [`src/camera_check.rs`](src/camera_check.rs), [`src/look.rs`](src/look.rs) | Camera layouts, the check before a take, and pictures for an agent |
| [`src/person.rs`](src/person.rs), [`src/net.rs`](src/net.rs), [`src/framing.rs`](src/framing.rs), [`src/backdrop.rs`](src/backdrop.rs) | Finding you and your face, following it, and blurring the room |
| [`src/journal.rs`](src/journal.rs) | What is written down during a recording, to save it after a crash |
| [`src/helper.rs`](src/helper.rs) | FFmpeg processes of a render, and skipping long cuts |
| [`src/resample.rs`](src/resample.rs) | Scaling for the zoom, the frame and the webcam |
| [`src/sound.rs`](src/sound.rs) | Cutting and levelling the sound on its way into the video |
| [`src/report.rs`](src/report.rs) | What `--report` prints |
| [`src/pw_portal_capture.c`](src/pw_portal_capture.c) | Standalone PipeWire + XDG portal capture helper |
| [`src/web_ui.rs`](src/web_ui.rs) | Web Studio server (`--web`) |
| [`docs/`](docs/) | Website, served by GitHub Pages |

## Roadmap

- [x] Rootless DRM cursor plane reader
- [x] Layer-shell Dynamic Island with dark and light themes
- [x] 240 Hz spring camera and trajectory planner
- [x] Zoom triggers of your own, and scroll-wheel zoom
- [x] Standalone PipeWire + portal + NVENC/VAAPI capture
- [ ] On-screen keystroke overlay (`Ctrl+C`, `Super+Enter`)
- [x] Webcam layouts, switched while recording or in the editor
- [x] Blurred room and a camera that follows your face
- [x] Editor with a live preview, sound, and every cut undoable
- [x] AI agents that direct a take over MCP
- [x] Recordings that survive a crash
- [x] Teleprompter with layout cues, camera check, voice leveling
- [x] Wallpaper padding and shadow frame around the recording
- [x] Screen, window, or area capture with desktop audio and microphone
- [x] WebM and GIF export, vertical and square shapes, trimming
- [x] Countdown, pause, and instant replay
- [ ] AV1 export (`av1_nvenc`, `av1_vaapi`)

## Contributing

Pull requests are welcome. [`CONTRIBUTING.md`](CONTRIBUTING.md) covers setup, and these are good places to start:

| Idea | Where | Difficulty |
| :--- | :--- | :---: |
| A new Island theme (Catppuccin, Nord, Gruvbox, Tokyo Night) | [`src/gui.rs`](src/gui.rs) `load_dynamic_island_css()` | Easy |
| A new camera preset (bouncy, slow cinematic, instant snap) | [`src/zoom_engine.rs`](src/zoom_engine.rs) | Easy |
| A new gesture trigger (circle cursor, hot corner) | [`src/zoom_engine.rs`](src/zoom_engine.rs) `ZoomComboBinding`, [`src/cursor.rs`](src/cursor.rs) | Medium |
| New effects (spotlight vignette, keystroke HUD) | [`src/studio_render.rs`](src/studio_render.rs), [`src/cursor_track.rs`](src/cursor_track.rs) | Medium |
| Multi-monitor capture or an audio waveform overlay | [`src/pw_portal_capture.c`](src/pw_portal_capture.c) | Advanced |

If HyperGSR is useful to you, a star helps other Linux and Rust developers find it.

## License

The interface uses [Inter](https://rsms.me/inter/) by Rasmus Andersson, bundled
under the SIL Open Font License ([`assets/fonts/Inter-LICENSE.txt`](assets/fonts/Inter-LICENSE.txt)).
You and your face are found with MediaPipe's selfie segmentation model (Apache 2.0) and YuNet (MIT); where they
come from and their licenses are in [`assets/models`](assets/models/README.md).

[MIT](LICENSE)
