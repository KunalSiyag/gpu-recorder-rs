//! Desktop-wide shortcuts that start, stop, and pause recording.
//!
//! Wayland gives apps no global key grabs, and COSMIC has no GlobalShortcuts
//! portal, so each shortcut is a desktop keybinding that runs
//! `hypergsr --toggle-recording` (or `--pause-recording`). That command
//! activates the running island's action over D-Bus.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const APP_ID: &str = "io.github.KunalSiyag.gpu_recorder_rs";
const APP_OBJECT_PATH: &str = "/io/github/KunalSiyag/gpu_recorder_rs";
/// The start/stop combination installed by [`install`], as shown to people.
pub const DEFAULT_LABEL: &str = "Ctrl+Alt+R";
pub const PAUSE_LABEL: &str = "Ctrl+Alt+P";
pub const CAMERA_LABEL: &str = "Ctrl+Alt+C";
pub const RETAKE_LABEL: &str = "Ctrl+Alt+Z";
pub const ASK_LABEL: &str = "Ctrl+Alt+A";

/// One desktop keybinding (always Ctrl+Alt plus `key`).
struct Binding {
    /// Command-line flag the keybinding runs.
    flag: &'static str,
    /// Island action the flag activates.
    action: &'static str,
    key: &'static str,
    /// What pressing it does, after its label.
    does: &'static str,
    label: &'static str,
    description: &'static str,
    /// GNOME custom-keybinding path.
    gnome_path: &'static str,
}

const BINDINGS: &[Binding] = &[
    Binding {
        flag: "--toggle-recording",
        action: "toggle-record",
        key: "r",
        does: "records",
        label: DEFAULT_LABEL,
        description: "HyperGSR: start or stop recording",
        gnome_path: "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/hypergsr/",
    },
    Binding {
        flag: "--pause-recording",
        action: "pause-record",
        key: "p",
        does: "pauses",
        label: PAUSE_LABEL,
        description: "HyperGSR: pause or continue recording",
        gnome_path: "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/hypergsr-pause/",
    },
    Binding {
        flag: "--toggle-camera",
        action: "toggle-camera",
        key: "c",
        does: "shows the camera",
        label: CAMERA_LABEL,
        description: "HyperGSR: fill the video with the camera, or go back",
        gnome_path: "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/hypergsr-camera/",
    },
    Binding {
        flag: "--retake",
        action: "retake",
        key: "z",
        does: "retakes",
        label: RETAKE_LABEL,
        description: "HyperGSR: say the line again; the last try is cut",
        gnome_path: "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/hypergsr-retake/",
    },
    Binding {
        flag: "--ask-ai",
        action: "ask-ai",
        key: "a",
        does: "asks the AI",
        label: ASK_LABEL,
        description: "HyperGSR: pause and ask the AI agent that helps",
        gnome_path: "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/hypergsr-ask/",
    },
];

/// Whether `flag` is one that a keybinding runs.
pub fn is_flag(flag: &str) -> bool {
    BINDINGS.iter().any(|b| b.flag == flag)
}

/// Shell command that connects Claude Code to the recorder.
pub fn mcp_command() -> String {
    format!("claude mcp add --scope user hypergsr -- {}", command_for("--mcp"))
}

/// Shell command the start/stop keybinding runs.
pub fn toggle_command() -> String {
    command_for(BINDINGS[0].flag)
}

fn command_for(flag: &str) -> String {
    if let Ok(id) = std::env::var("FLATPAK_ID") {
        return format!("flatpak run {id} {flag}");
    }
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "hypergsr".to_string());
    if exe.chars().all(|c| c.is_alphanumeric() || "_@+=:,./-".contains(c)) {
        format!("{exe} {flag}")
    } else {
        format!("'{}' {flag}", exe.replace('\'', r"'\''"))
    }
}

/// Runs a shortcut's command-line `flag` (such as `--toggle-recording`)
/// against the running island. Start/stop with no
/// island running starts one that begins recording right away.
pub fn activate_running_recorder(flag: &str) -> Result<()> {
    let Some(binding) = BINDINGS.iter().find(|b| b.flag == flag) else {
        bail!("unknown shortcut {flag}");
    };
    if activate_in_running(binding.action, None)? {
        return Ok(());
    }
    if binding.action != "toggle-record" {
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    Command::new(exe)
        .env("HYPERGSR_START_RECORDING", "1")
        .spawn()
        .context("cannot start HyperGSR")?;
    Ok(())
}

/// Activates the running island's `action` over D-Bus. `Ok(false)` when no
/// island is running.
pub fn activate_in_running(action: &str, param: Option<glib::Variant>) -> Result<bool> {
    use gio::prelude::*;
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
        .context("cannot reach the D-Bus session bus")?;
    let running = bus
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            Some(&(APP_ID,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            2000,
            gio::Cancellable::NONE,
        )
        .ok()
        .and_then(|reply| reply.child_value(0).get::<bool>())
        .unwrap_or(false);
    if !running {
        return Ok(false);
    }
    let params: Vec<glib::Variant> = param.into_iter().collect();
    let platform = std::collections::HashMap::<String, glib::Variant>::new();
    bus.call_sync(
        Some(APP_ID),
        APP_OBJECT_PATH,
        "org.gtk.Actions",
        "Activate",
        Some(&(action, params, platform).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        5000,
        gio::Cancellable::NONE,
    )
    .with_context(|| format!("the running HyperGSR did not accept {action}"))?;
    Ok(true)
}

fn desktop() -> String {
    std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_ascii_lowercase()
}

fn cosmic_file() -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|dir| dir.is_absolute());
    let config = config.unwrap_or_else(|| crate::bundled::home_dir().join(".config"));
    config.join("cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom")
}

/// Whether the start/stop keybinding exists on this desktop.
pub fn installed() -> bool {
    installed_binding(&BINDINGS[0])
}

/// Whether every HyperGSR keybinding exists on this desktop.
pub fn all_installed() -> bool {
    BINDINGS.iter().all(installed_binding)
}

fn installed_binding(binding: &Binding) -> bool {
    let d = desktop();
    if d.contains("cosmic") {
        return std::fs::read_to_string(cosmic_file()).is_ok_and(|t| cosmic_command(&t, binding.flag).is_some_and(runs));
    }
    if d.contains("gnome") {
        return gnome_get(&format!("{GNOME_KEY}:{}", binding.gnome_path), "command")
            .and_then(|c| glib::Variant::parse(Some(glib::VariantTy::STRING), &c).ok()?.get::<String>())
            .is_some_and(|c| c.contains(binding.flag) && runs(&c));
    }
    false
}

/// Adds the keybindings to COSMIC or GNOME. Elsewhere, returns an error that
/// tells the user which command to bind.
pub fn install() -> Result<String> {
    if std::env::var_os("FLATPAK_ID").is_some() {
        bail!(
            "the Flatpak cannot change desktop shortcuts; bind {DEFAULT_LABEL} to `{}` in your keyboard settings",
            toggle_command()
        );
    }
    let d = desktop();
    let skipped = if d.contains("cosmic") {
        install_cosmic()?
    } else if d.contains("gnome") {
        BINDINGS.iter().try_for_each(install_gnome)?;
        Vec::new()
    } else {
        bail!(
            "bind {DEFAULT_LABEL} to `{}` in your desktop's keyboard settings",
            toggle_command()
        )
    };
    Ok(summary(&skipped))
}

/// Tells which keys do what now, and which ones were taken. The drawer has
/// room for some 80 characters.
fn summary(skipped: &[&str]) -> String {
    let set_up = BINDINGS.iter().filter(|b| !skipped.contains(&b.label));
    let set_up: Vec<String> = set_up.map(|b| format!("{} {}", b.key.to_uppercase(), b.does)).collect();
    let taken = if skipped.is_empty() { String::new() } else { format!(". Taken: {}", skipped.join(", ")) };
    format!("Ctrl+Alt with {}{taken}", set_up.join(", "))
}

/// Whether the program that a shortcut's `command` starts is still there: it
/// may have been moved or updated since.
fn runs(command: &str) -> bool {
    let program = match command.strip_prefix('\'') {
        Some(quoted) => quoted.split('\'').next(),
        None => command.split(' ').next(),
    };
    program.is_some_and(|p| !p.starts_with('/') || Path::new(p).exists())
}

/// The command of the COSMIC shortcut that runs `flag`.
fn cosmic_command<'a>(text: &'a str, flag: &str) -> Option<&'a str> {
    let end = text.find(flag)? + flag.len();
    let start = text[..end].rfind("Spawn(\"")? + "Spawn(\"".len();
    Some(&text[start..end])
}

/// Adds the keybindings to COSMIC's file of custom shortcuts, after a
/// one-time backup. Returns the labels skipped because another shortcut
/// already uses them.
fn install_cosmic() -> Result<Vec<&'static str>> {
    let path = cosmic_file();
    let old = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => "{\n}\n".to_string(),
        // Not to be replaced: these are the user's own shortcuts.
        Err(err) => bail!("cannot read {} ({err})", path.display()),
    };
    let (text, skipped) = with_bindings(old.clone()).with_context(|| format!("in {}", path.display()))?;
    if text == old {
        return Ok(skipped);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let backup = path.with_file_name("custom.hypergsr-backup");
    if path.exists() && !backup.exists() {
        std::fs::copy(&path, &backup).context("cannot back up the COSMIC shortcuts")?;
    }
    let tmp = path.with_file_name("custom.hypergsr-tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(skipped)
}

/// Adds the keybindings to `text`, COSMIC's custom shortcuts as a RON map, and
/// says which it left out. Those that start a program that has moved are put
/// right. Nothing else is touched.
fn with_bindings(mut text: String) -> Result<(String, Vec<&'static str>)> {
    let mut skipped = Vec::new();
    for binding in BINDINGS {
        let command = command_for(binding.flag).replace('\\', "\\\\").replace('"', "\\\"");
        if let Some(old) = cosmic_command(&text, binding.flag) {
            if !runs(old) {
                text = text.replacen(old, &command, 1);
            }
            continue;
        }
        if cosmic_has_binding(&text, &["Alt", "Ctrl"], binding.key) {
            if binding.action == "toggle-record" {
                bail!("{DEFAULT_LABEL} is already used by another COSMIC shortcut");
            }
            skipped.push(binding.label);
            continue;
        }
        let Some(end) = text.rfind('}') else {
            bail!("this is not a list of shortcuts");
        };
        let entry = format!(
            "    (\n        modifiers: [\n            Ctrl,\n            Alt,\n        ],\n        key: \"{}\",\n        description: Some(\"{}\"),\n    ): Spawn(\"{command}\"),\n",
            binding.key, binding.description
        );
        let head = text[..end].trim_end();
        let sep = if head.ends_with('{') || head.ends_with(',') { "\n" } else { ",\n" };
        text = format!("{head}{sep}{entry}{}", &text[end..]);
    }
    Ok((text, skipped))
}

fn cosmic_has_binding(text: &str, modifiers: &[&str], key: &str) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find("modifiers:") {
        rest = &rest[start + "modifiers:".len()..];
        let Some(close) = rest.find(']') else { break };
        let mut mods: Vec<&str> = rest[..close]
            .trim_start_matches(|c: char| c.is_whitespace() || c == '[')
            .split(',')
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .collect();
        mods.sort_unstable();
        let after = &rest[close..];
        let entry_key = after
            .find("key:")
            .map(|k| after[k + 4..].trim_start())
            .and_then(|k| k.strip_prefix('"'))
            .and_then(|k| k.split('"').next());
        if mods == modifiers && entry_key.is_some_and(|k| k.eq_ignore_ascii_case(key)) {
            return true;
        }
    }
    false
}

const GNOME_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
const GNOME_KEY: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";

fn gnome_get(schema: &str, key: &str) -> Option<String> {
    let out = Command::new("gsettings").args(["get", schema, key]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn gnome_set(schema: &str, key: &str, value: &str) -> Result<()> {
    let status = Command::new("gsettings").args(["set", schema, key, value]).status()?;
    if !status.success() {
        bail!("gsettings could not set {key}");
    }
    Ok(())
}

fn install_gnome(binding: &Binding) -> Result<()> {
    let path = binding.gnome_path;
    let list = gnome_get(GNOME_SCHEMA, "custom-keybindings").context("gsettings is not available")?;
    if !list.contains(path) {
        let inner = list.trim_start_matches("@as").trim().trim_start_matches('[').trim_end_matches(']').trim();
        let updated = if inner.is_empty() {
            format!("['{path}']")
        } else {
            format!("[{inner}, '{path}']")
        };
        gnome_set(GNOME_SCHEMA, "custom-keybindings", &updated)?;
    }
    let schema = format!("{GNOME_KEY}:{path}");
    gnome_set(&schema, "name", &format!("'{}'", binding.description))?;
    let command = command_for(binding.flag).replace('\\', "\\\\").replace('"', "\\\"");
    gnome_set(&schema, "command", &format!("\"{command}\""))?;
    gnome_set(&schema, "binding", &format!("'<Control><Alt>{}'", binding.key))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_what_every_key_does() {
        let all = summary(&[]);
        assert!(all.len() < 82, "{all}");
        for key in ["R records", "P pauses", "C shows", "Z retakes", "A asks"] {
            assert!(all.contains(key), "{key}: {all}");
        }
        let some = summary(&[CAMERA_LABEL]);
        assert!(some.ends_with("Taken: Ctrl+Alt+C") && !some.contains("shows"), "{some}");
    }

    #[test]
    fn a_shortcut_to_a_program_that_moved_is_not_ready() {
        let here = std::env::current_exe().unwrap().display().to_string();
        let text = format!("{{ (key: \"r\"): Spawn(\"{here} --retake\"), (key: \"p\"): Spawn(\"/gone/hypergsr --pause-recording\"), }}");
        assert!(cosmic_command(&text, "--retake").is_some_and(runs));
        assert_eq!(cosmic_command(&text, "--pause-recording"), Some("/gone/hypergsr --pause-recording"));
        assert!(!runs("/gone/hypergsr --pause-recording") && !runs("'/gone too/hypergsr' --retake"));
        assert!(runs("hypergsr --retake") && runs("flatpak run some.app --retake"));
        assert_eq!(cosmic_command(&text, "--ask-ai"), None);
    }

    #[test]
    fn the_users_own_cosmic_shortcuts_stay_as_they_are() {
        let own = "    (\n        modifiers: [\n            Ctrl,\n            Alt,\n        ],\n        key: \"c\",\n    ): Spawn(\"calculator \\\"x\\\"\")";
        let moved = "    (\n        modifiers: [\n            Super,\n        ],\n        key: \"F9\",\n    ): Spawn(\"/gone/hypergsr --retake\")";
        let (text, skipped) = with_bindings(format!("{{\n{own},\n{moved}\n}}\n")).unwrap();
        assert!(text.contains(own), "{text}");
        assert_eq!(skipped, [CAMERA_LABEL]);
        // Their own key for it is kept, and works again.
        assert!(text.contains("F9") && !text.contains("/gone/"), "{text}");
        assert_eq!(text.matches("--retake").count(), 1);
        assert_eq!(text.matches("Spawn(").count(), 5);
        assert_eq!(text.matches('(').count(), text.matches(')').count());
        // Doing it again changes nothing.
        assert_eq!(with_bindings(text.clone()).unwrap(), (text, skipped));
        assert!(with_bindings("nonsense".to_string()).is_err());
    }

    #[test]
    fn finds_existing_cosmic_bindings() {
        let text = "{\n    (\n        modifiers: [\n            Ctrl,\n            Alt,\n        ],\n        key: \"R\",\n    ): Spawn(\"x\"),\n    (\n        modifiers: [\n            Super,\n        ],\n        key: \"r\",\n    ): Spawn(\"y\"),\n}\n";
        assert!(cosmic_has_binding(text, &["Alt", "Ctrl"], "r"));
        assert!(cosmic_has_binding(text, &["Super"], "r"));
        assert!(!cosmic_has_binding(text, &["Alt", "Super"], "r"));
    }
}

