# Changelog

All notable changes to HyperGSR. Versions follow [Semantic Versioning](https://semver.org/).

## 1.3.1 (2026-12-29)

If you record with an AI agent and the room blur on, please update.

### Fixed

- **An AI agent can no longer lower the room blur**, in the settings or for one check of the camera; it can only blur more. Its live pictures are blurred at least as much as the video being recorded.
- **An agent gets no picture of a pause**, also not in the first seconds after it, when the newest picture could still be one from the pause.
- The consent dialog's **Always** counts for any agent, and the README now says so. It also said that an agent learns nothing from before you let it in: it hears no live events from before, but it can open your earlier HyperGSR recordings.
- Files of a recording that is still running are hidden (`.HyperGSR_…`). COSMIC's file manager kept a processor core busy with previews of them long after they were gone. Footage that cannot be saved is still left to you under a visible name.

## 1.3.0 (2026-12-28)

### Added

- **Editor.** Cut the latest recording (or any video) anywhere, on a time line with its sound, pictures, marks, and layouts. Shortened pauses and lines said again show as what they are and can be put back one by one; everything can be undone, and unfinished edits are kept. The preview shows and plays exactly what will be saved. Videos from elsewhere keep their colors, speed, and shape, also turned ones from a phone. Export as 16:9, 9:16 or 1:1, in MP4, WebM (VP9/Opus) or GIF, with auto-zoom, click ripples and the background switched on or off; an export can be cancelled. The five most recent recordings keep their raw capture in `~/.cache/hypergsr/projects` (6 GB at most) so exports re-render from the original. Open it with **Edit** on the island or `--edit <video>`.
- **Webcam.** Record the webcam beside the screen, at up to 1080p, kept in sync on the kernel's monotonic clock. With several cameras you choose one. If it is missing, in use, or unplugged, you are told right away.
- **Blurred room.** **Soft blur** and **Strong blur** blur what is behind you, also what the AI agent sees. **Follow face** keeps your face in the right place of every layout. Both run on your own processor, can be seen live in **Check camera** and changed in the editor; the camera's file on disk stays as it was filmed. The blur is made for one person in the picture.
- **Recordings survive a crash.** What was recorded reaches the disk every two seconds, with a journal of its cuts, layouts, retakes, and clicks. After a crash, a power cut, or a full disk, the next start saves the recording like any other; `--recover` (`--json`) does it from a shell. If something is missing in a video in the end, HyperGSR says what.
- **Camera layouts.** Show the camera as a bubble, a card, side by side with the screen (stacked in vertical and square videos), or filling the picture, or show only the screen. Switch on the island while recording, with **Ctrl+Alt+C** or `--scene <name>`; the pictures glide from one layout to the next. The editor can change the layout from any point on.
- **Teleprompter.** Your script under the camera, following your voice: it scrolls while you speak and, with whisper.cpp, finds your place when you skip or repeat a line. A line such as `[split]` switches the layout when you reach it.
- **Retakes.** Say a line again after **Ctrl+Alt+Z**, the island's retake button or `--retake`, and the earlier try is cut when saving. With transcription, saying "retake", "cut that" or "scratch that" does the same, and of a script line read twice in a row the later try stays. What you say beside the script is not cut, and when it is not clear what you meant, both tries stay.
- **Shortened pauses.** **Shorten** or **Tight** trims the silences of a recording with a microphone when it is saved.
- **AI agent.** `--mcp` serves the recorder to agents over the Model Context Protocol, and `--agent <tool>` to shells: they can run the teleprompter, check camera and microphone, follow the take, ask for a line again, switch layouts and make edited copies. Nothing works before you allow it, an agent learns nothing from before that, and there is no tool that deletes a recording. Lines reach the agent about half a second after you end them. **Ctrl+Alt+A** (`--ask-ai`) pauses to ask the agent something.
- **Local transcription** through whisper.cpp's `whisper-server` when it is installed (`HYPERGSR_WHISPER`, `HYPERGSR_WHISPER_MODEL`); sound never leaves the computer.
- **Camera check.** See the camera before recording, as it will look in the video, with advice on light, frame rate, where you sit, and voice level.
- **Voice leveling.** Recordings with a microphone are saved at -14 LUFS.
- **Countdown and Pause.** A 3- or 5-second countdown once the screen share is live, and a Pause button (**Ctrl+Alt+P**); both are cut from the video, audio included. Stop during the countdown cancels.
- **Instant replay.** Keep the last 30 seconds or 2 minutes in a buffer on disk and save them as a clip without stopping.
- **Smooth studio cursor.** Where the portal sends the cursor separately (COSMIC, GNOME, KDE), it is drawn back on a smoothed path at Normal or Large size.
- **Click ripples** in the saved video, with clicks read from `/dev/input` on Wayland (needs the `input` group; keyboards are never opened).
- **Choice of the microphone.** With several microphones, the drawer shows which one is recorded and switches to another. When that one is unplugged, the one your desktop is set to is recorded.
- **Microphone noise reduction**, on by default.
- **Hide bar** hides the island while recording so it is not in the video; a notification offers Stop and Pause.
- Window recordings and multi-monitor setups zoom by the recorded stream's own cursor.
- Screen, window (which you may resize while you record) or area capture; desktop audio, microphone or both; presentation backgrounds with padding, rounded corners and shadow; a choice of save folder.
- `--help`, `--version`, `--recover`, `--pause-recording`, `--edit`, `--replay`, `--scene`, `--toggle-camera`, `--retake`, `--ask-ai`, `--mcp`, `--agent`, and `--aspect`, `--format`, `--cut`, `--webcam`, `--scenes`, `--level-voice` for `--render-capture`.

### Fixed

- The picture is in step with the sound to within a frame, however busy the computer is. A busy computer or a slow disk no longer costs frames either, also with sound and in 4K.
- Ctrl+C in a terminal, closing it, or logging out stops a recording and saves it, also when HyperGSR was started through npm.
- A double click on **Record** records, instead of starting and ending at once.
- Everything in the windows can be reached with the keyboard and has a name for screen readers, and texts in the light theme are easier to read.
- Auto-zoom follows the cursor whichever graphics card shows it, also on laptops with two, and after a change of resolution.
- Shaking the pointer toggles the zoom at a normal speed; it took a violent shake before.
- A key or click for the zoom toggles it once on HyperGSR's own window too, not twice, and in Hold mode **Lock zoom** stays locked.
- On X11, keys are not read any more while you type. Only the key you chose for the zoom is looked at.
- A graphics card that is busy or out of memory no longer costs the zoom: the video is rendered on the processor instead. If saving fails, the message says why.
- **Play latest** starts your video player with your own settings, not with those HyperGSR draws its windows with, and says so if no app can open the video.
- `--report` tells what the computer has instead of made-up versions and features.
- Starting HyperGSR no longer leaves an empty `recordings` folder in the folder it was started from.
- Recordings no longer end after a few seconds on a still screen: video time follows the wall clock.
- A broken screen share pauses the recording instead of ending it; **Resume** continues in the same video.
- The area picker no longer shows a black screen in the Flatpak on COSMIC. Sandboxed apps get no layer-shell there, and the compositor backs fullscreen windows with an opaque fill, so the picker draws a still from the Screenshot portal behind the selection.
- A monitor that is turned, or a picture that arrives upside down, is recorded upright where the desktop says how it lies.
- The island can be dragged by any empty part of its top bar. Without layer-shell it uses GTK's own window handle; with it, a drag starts only after the pointer moves 6 px, so button clicks stay clicks.

### Security

- Only Web Studio's own page can use the server that `--web` starts. While it ran, any website open in your browser could start a recording through it, and with a trick read what it knew: where the pointer is and, on X11, which keys are pressed.

### Changed

- The **Shake** trigger for the zoom no longer also takes the middle button, which people paste and close tabs with. **Middle** is a trigger of its own.
- **Auto-zoom of the saved video is planned anew.** The camera is there when a click lands instead of setting off then, holds still while you type, shows clicks that belong together in one view instead of zooming out and in again, never jumps at a cut, and starts and ends wide. Zoom depth, speed, and mode from the Studio drawer now count for the saved video too.
- **Saving is much faster.** A minute of 1080p60 with zoom takes about 14 s instead of 37 s on a laptop with an RTX 3050, and less than a third of the processor time. Frames are drawn in parallel, the graphics card decodes the screen (and the camera) and gets ready early, long cuts are skipped, and the sound is prepared alongside.
- **HyperGSR rests when nothing happens.** While you do not record, the bar takes no processor time; it woke up 60 times a second before. On X11 and GNOME it needs a third of the memory, 50 MB instead of 146 MB.
- Zoomed and scaled pictures are sharper, and fine lines no longer flicker in a recording shown small.
- The capture helper speaks protocol 6 (`READY` carries the monotonic time of video time zero).
- CI runs `cargo clippy --all-targets -- -D warnings`, builds the capture helper with warnings as errors, and checks that the Flatpak's source list matches `Cargo.lock`.
- The Flatpak can write WebM and use your webcam. For the webcam it may now reach all your devices, as Flatpak has no permission for cameras alone; the README says how to take that away again.
- Building needs Rust 1.92 or newer (`rust-version`); `install.sh` says so before installing anything.
- Selected segments, tabs and action chips are neutral graphite (white in the light theme) instead of indigo; red and green keep their meaning, and amber is the one highlight.

## 1.2.0 (2026-10-17)

Desktop integration: an app menu entry for npm installs, a Flatpak bundle, and an app ID shared by all install methods.

## 1.1.0 (2026-10-17)

More accurate cursor tracking and packages that run outside a source checkout.

## 1.0.0 (2026-10-16)

First release.
