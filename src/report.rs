//! What `--report` prints, for bug reports: what this computer has, as far
//! as it can be found out. What is unknown stays empty and is never guessed.

use crate::ffmpeg::{self, VideoEncoder};
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct Report {
    hypergsr: &'static str,
    kernel: Option<String>,
    /// "wayland" or "x11".
    display_server: Option<String>,
    desktop: Option<String>,
    flatpak: bool,
    gpus: Vec<Gpu>,
    /// Connected displays and their best mode.
    displays: Vec<String>,
    ffmpeg: Option<String>,
    /// What recordings are encoded with; it was tried and works.
    encoder: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Gpu {
    card: String,
    vendor: Option<String>,
    name: Option<String>,
    driver: Option<String>,
    driver_version: Option<String>,
}

impl Report {
    /// Asks the system and FFmpeg, which takes a moment.
    pub fn probe() -> Self {
        let root = Path::new("/");
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let encoder = match &ffmpeg::capabilities().encoder {
            _ if !ffmpeg::capabilities().ffmpeg => None,
            VideoEncoder::Nvenc => Some("h264_nvenc".to_string()),
            VideoEncoder::Vaapi { device } => Some(format!("h264_vaapi on {}", device.display())),
            VideoEncoder::X264 => Some("libx264".to_string()),
        };
        Self {
            hypergsr: env!("CARGO_PKG_VERSION"),
            kernel: read(&root.join("proc/sys/kernel/osrelease")),
            display_server: var("XDG_SESSION_TYPE"),
            desktop: var("XDG_CURRENT_DESKTOP"),
            flatpak: Path::new("/.flatpak-info").exists(),
            gpus: gpus(root),
            displays: displays(root),
            ffmpeg: ffmpeg_version(),
            encoder,
        }
    }
}

/// The file's text without the line end, if it has any.
fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn ffmpeg_version() -> Option<String> {
    let out = crate::ffmpeg::command().arg("-version").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.strip_prefix("ffmpeg version ")?.split_whitespace().next().map(str::to_string)
}

/// Names in `/sys/class/drm`, in order: "card0", "card0-DP-1", and so on.
fn drm(root: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(root.join("sys/class/drm")).into_iter().flatten().flatten();
    let mut names: Vec<String> = entries.map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.retain(|n| n.starts_with("card"));
    names.sort();
    names
}

fn gpus(root: &Path) -> Vec<Gpu> {
    drm(root)
        .into_iter()
        .filter(|name| !name.contains('-'))
        .map(|card| {
            let device = root.join("sys/class/drm").join(&card).join("device");
            let vendor = read(&device.join("vendor")).map(|id| match id.as_str() {
                "0x10de" => "NVIDIA".to_string(),
                "0x1002" => "AMD".to_string(),
                "0x8086" => "Intel".to_string(),
                _ => id,
            });
            let last = |path: std::path::PathBuf| path.file_name().map(|n| n.to_string_lossy().into_owned());
            let driver = std::fs::read_link(device.join("driver")).ok().and_then(last);
            // NVIDIA's own driver says more; the others come with the kernel.
            let nvidia = (driver.as_deref() == Some("nvidia")).then(|| root.join("proc/driver/nvidia"));
            let name = nvidia.as_ref().and_then(|dir| {
                let address = device.canonicalize().ok().and_then(last)?;
                let about = read(&dir.join("gpus").join(address).join("information"))?;
                about.lines().find_map(|l| l.strip_prefix("Model:")).map(|m| m.trim().to_string())
            });
            let driver_version = nvidia.and_then(|dir| {
                let about = read(&dir.join("version"))?;
                let number = |w: &&str| w.contains('.') && w.starts_with(|c: char| c.is_ascii_digit());
                about.lines().next()?.split_whitespace().find(number).map(str::to_string)
            });
            Gpu { card, vendor, name, driver, driver_version }
        })
        .collect()
}

fn displays(root: &Path) -> Vec<String> {
    drm(root)
        .iter()
        .filter_map(|name| {
            let dir = root.join("sys/class/drm").join(name);
            let (_, connector) = name.split_once('-')?;
            if read(&dir.join("status")).as_deref() != Some("connected") {
                return None;
            }
            let mode = read(&dir.join("modes")).and_then(|m| m.lines().next().map(str::to_string));
            Some(mode.map_or_else(|| connector.to_string(), |mode| format!("{connector} {mode}")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_what_is_there_and_invents_nothing() {
        let root = std::env::temp_dir().join(format!("hypergsr-report-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        assert!(gpus(&root).is_empty() && displays(&root).is_empty());

        let put = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let link = |to: &str, path: &str| {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(root.join(to), root.join(path)).unwrap();
        };
        put("sys/devices/0000:01:00.0/vendor", "0x10de\n");
        put("sys/devices/0000:06:00.0/vendor", "0x1002\n");
        put("sys/drivers/nvidia/bind", "");
        put("sys/drivers/amdgpu/bind", "");
        link("sys/drivers/nvidia", "sys/devices/0000:01:00.0/driver");
        link("sys/drivers/amdgpu", "sys/devices/0000:06:00.0/driver");
        link("sys/devices/0000:01:00.0", "sys/class/drm/card0/device");
        link("sys/devices/0000:06:00.0", "sys/class/drm/card1/device");
        put("proc/driver/nvidia/gpus/0000:01:00.0/information", "Model: \t\t NVIDIA GeForce RTX 4060\nIRQ: 96\n");
        put("proc/driver/nvidia/version", "NVRM version: NVIDIA UNIX x86_64 Kernel Module  580.95.05  Tue Sep\nGCC version: 13.3.0\n");
        put("sys/class/drm/card0-DP-1/status", "disconnected\n");
        put("sys/class/drm/card1-eDP-1/status", "connected\n");
        put("sys/class/drm/card1-eDP-1/modes", "2560x1600\n1920x1080\n");
        put("sys/class/drm/renderD128/dev", "226:128\n");
        let some = |s: &str| Some(s.to_string());
        let nvidia = Gpu {
            card: "card0".into(),
            vendor: some("NVIDIA"),
            name: some("NVIDIA GeForce RTX 4060"),
            driver: some("nvidia"),
            driver_version: some("580.95.05"),
        };
        let amd = Gpu { card: "card1".into(), vendor: some("AMD"), name: None, driver: some("amdgpu"), driver_version: None };
        assert_eq!(gpus(&root), [nvidia, amd]);
        assert_eq!(displays(&root), ["eDP-1 2560x1600"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
