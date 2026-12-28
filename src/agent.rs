//! Lets an AI agent on this computer help with a recording while it runs:
//! operate the recorder, run the teleprompter, see the camera and the
//! recorded screen, read what is being said, and edit the result.
//!
//! The recorder listens on a socket only this user can open. A request is a
//! line of JSON, `{"tool": "status", "args": {}, "client": "Claude Code"}`,
//! and so is the answer, `{"ok": …}` or `{"error": "…"}`. Agents usually get
//! there through `mcp` (`--mcp`), or with `--agent <tool> [json]`.
//!
//! Nothing works before the user has allowed it, for each agent on its own.
//! The island shows while an agent is at work and can send it away, which also
//! ends what it is waiting for. There is no tool that deletes a recording.

use crate::backgrounds::PRESETS;
use crate::edit::{self, Take};
use crate::live::Live;
use crate::settings::{
    AgentAccess, Aspect, AudioMode, BackgroundKind, CameraLayout, CaptureSource, ExportFormat, Quality, RoomBlur, Webcam,
};
use crate::speech::{Pace, Span};
use crate::state::{Finished, Phase, SharedStudioState};
use crate::transcribe::Phrase;
use anyhow::{bail, Context, Result};
use gtk4::prelude::*;
use parking_lot::{Condvar, Mutex};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Clients give up on a call after a minute; nothing here takes longer.
const PATIENCE: Duration = Duration::from_secs(50);
/// An agent that asked for something this recently is at work.
const AT_WORK: Duration = Duration::from_secs(240);

// ------------------------------------------------------------------- access

/// An agent, as far as one can be told from another.
#[derive(Debug, Clone, PartialEq)]
pub struct Guest {
    /// What it calls itself, which can be anything.
    pub name: String,
    /// The program it runs in, as the system knows it.
    pub program: Option<String>,
}

/// After this many times "Not now" nobody else may ask: a program could go on
/// under new names until the user gives in.
const REFUSALS: usize = 3;

/// Who may use the recorder, and who does.
#[derive(Default)]
pub struct Access {
    /// The user's answers, for as long as the recorder runs.
    answers: Vec<(Guest, bool)>,
    /// The agent the user is being asked about.
    asking: Option<Guest>,
    /// The user sent everyone away.
    sent_away: bool,
    /// The agent that was here last, and when.
    last: Option<(String, Instant)>,
    /// Everyone who was let in, and the newest event of that moment. What was
    /// before is not for them.
    admitted: Vec<(Guest, u64)>,
}

impl Access {
    /// Whether `guest` may do things; `None` when the user has to be asked.
    pub fn allows(&self, setting: AgentAccess, guest: &Guest) -> Option<bool> {
        match setting {
            _ if self.sent_away => Some(false),
            AgentAccess::Off => Some(false),
            AgentAccess::Always => Some(true),
            AgentAccess::Ask => {
                let refused = self.answers.iter().filter(|a| !a.1).count() >= REFUSALS;
                self.answers.iter().find(|a| a.0 == *guest).map(|a| a.1).or(refused.then_some(false))
            }
        }
    }

    /// Whether any agent may do things.
    pub fn allowed(&self, setting: AgentAccess) -> Option<bool> {
        match setting {
            AgentAccess::Ask if !self.sent_away => self.answers.iter().any(|a| a.1).then_some(true),
            _ => Some(setting == AgentAccess::Always && !self.sent_away),
        }
    }

    /// Why an agent may not, for the agent.
    fn refusal(&self, setting: AgentAccess) -> &'static str {
        if self.sent_away {
            "The user has sent you away from HyperGSR. Stop here, and do not try again on your own. Only they can let \
             you back in, with Ask first or Always in HyperGSR under Studio."
        } else if setting == AgentAccess::Off {
            "The user does not let AI agents use HyperGSR. Do not ask again on your own. Only they can change it, in \
             HyperGSR under Studio."
        } else {
            "The user said not now. Go on without HyperGSR, and do not ask again on your own. Only they can change \
             their mind, with Ask first or Always in HyperGSR under Studio."
        }
    }

    /// Notes that the user is being asked about `guest`; `false` when a
    /// question is open already.
    pub fn ask(&mut self, guest: &Guest) -> bool {
        let free = self.asking.is_none();
        if free {
            self.asking = Some(guest.clone());
        }
        free
    }

    /// Whether the question about `guest` is still open.
    pub fn is_asking(&self, guest: &Guest) -> bool {
        self.asking.as_ref() == Some(guest)
    }

    /// The question about `guest` is gone, with an answer or without one.
    pub fn asked(&mut self, guest: &Guest, answer: Option<bool>) {
        let Some(guest) = self.asking.take_if(|g| g == guest) else { return };
        if let Some(answer) = answer {
            self.answers.retain(|a| a.0 != guest);
            self.answers.push((guest, answer));
        }
    }

    /// `guest` is at work, and may know what happens after event `newest`.
    fn admit(&mut self, guest: &Guest, newest: u64) {
        self.last = Some((guest.name.clone(), Instant::now()));
        if !self.admitted.iter().any(|a| a.0 == *guest) {
            self.admitted.push((guest.clone(), newest));
        }
    }

    /// The last event that is none of `guest`'s business.
    fn before(&self, guest: &Guest) -> u64 {
        self.admitted.iter().find(|a| a.0 == *guest).map_or(u64::MAX, |a| a.1)
    }

    pub fn send_away(&mut self) {
        self.sent_away = true;
    }

    /// What was answered before no longer counts.
    pub fn forget(&mut self) {
        *self = Access { asking: self.asking.take(), ..Access::default() };
    }

    pub fn is_active(&self) -> bool {
        !self.sent_away && self.last.as_ref().is_some_and(|l| l.1.elapsed() < AT_WORK)
    }

    /// The agent at work.
    pub fn name(&self) -> Option<&str> {
        self.last.as_ref().filter(|_| self.is_active()).map(|l| l.0.as_str())
    }
}

/// A name to show, from whatever the client says about itself.
fn shown_name(client: &str) -> String {
    let name: String = client.chars().filter(|c| c.is_alphanumeric() || " -_.".contains(*c)).take(40).collect();
    match name.trim() {
        "" => "An AI agent".to_string(),
        "claude-code" => "Claude Code".to_string(),
        name => name.to_string(),
    }
}

/// The name of a process, the file it runs, and the process that started it.
fn process(pid: i32) -> Option<(String, String, i32)> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).map(str::trim);
    let file = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let file = file.file_name()?.to_string_lossy().into_owned();
    Some((field("Name:")?.to_string(), file, field("PPid:")?.parse().ok()?))
}

/// The program an agent at the other end of `stream` runs in. A made-up name
/// is easy to give; this is what the system says.
fn program_of(stream: &UnixStream) -> Option<String> {
    let mut peer = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let (level, option) = (libc::SOL_SOCKET, libc::SO_PEERCRED);
    let got = unsafe { libc::getsockopt(stream.as_raw_fd(), level, option, (&raw mut peer).cast(), &mut size) };
    let mut pid = if got == 0 { peer.pid } else { 0 };
    // From our own command up past the shells that started it.
    for _ in 0..16 {
        if pid <= 1 {
            break;
        }
        // By the file that runs: its name and its arguments are its own choice.
        let (name, file, parent) = process(pid)?;
        let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let script = line.split(|b| *b == 0).nth(1).map(String::from_utf8_lossy);
        let is_ours = |w: &str| w.contains("hypergsr") || w.contains("gpu-recorder-rs");
        let ours = is_ours(&file) || file == "node" && script.is_some_and(|w| w.starts_with('/') && is_ours(&w));
        let shells = ["sh", "bash", "dash", "zsh", "fish", "env", "timeout", "coreutils", "busybox"];
        if !ours && !shells.contains(&file.as_str()) {
            return Some(name.chars().filter(|c| !c.is_control()).take(24).collect());
        }
        pid = parent;
    }
    None
}

/// Whether the program at the other end of `stream` is gone.
fn hung_up(stream: &UnixStream) -> bool {
    let mut end = libc::pollfd { fd: stream.as_raw_fd(), events: 0, revents: 0 };
    unsafe { libc::poll(&raw mut end, 1, 0) == 1 && end.revents & (libc::POLLHUP | libc::POLLERR) != 0 }
}

/// Whether a question to the user would end up in their video.
pub fn is_filmed(state: &SharedStudioState) -> bool {
    let g = state.lock();
    g.is_recording() && g.screen_is_in_video()
}

/// Returns once `guest` may go on; asks the user first if it has to be.
fn authorize(state: &SharedStudioState, live: &Live, guest: &Guest, deadline: Instant, from: &UnixStream) -> Result<()> {
    let mut asked = false;
    loop {
        let setting = state.lock().settings.agent_access;
        let filmed = is_filmed(state);
        let asking = {
            let access = live.access.lock();
            match access.allows(setting, guest) {
                Some(true) => break,
                Some(false) => bail!("{}", access.refusal(setting)),
                None => access.asking.clone(),
            }
        };
        if filmed {
            bail!(
                "Nothing was done. The user has not let you in yet, and cannot be asked now: they are recording their \
                 screen, and the question would be in the video. Try again after that recording."
            );
        }
        match asking {
            Some(other) if other == *guest => asked = true,
            // Another agent's question comes first.
            Some(_) => {}
            None if asked => {
                bail!("The user closed the question without an answer. Ask them whether they want your help first.")
            }
            None => {
                let (st, guest) = (state.clone(), guest.clone());
                on_island(move |app| {
                    crate::agent_ui::ask_permission(app, &st, &guest);
                    Ok(())
                })?;
                asked = true;
            }
        }
        if Instant::now() > deadline {
            bail!("Waiting for the user's permission. Ask them to press Allow in the HyperGSR window, then try again.");
        }
        if hung_up(from) {
            live.access.lock().asked(guest, None);
            bail!("nobody is waiting for the answer any more");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let newest = live.seq();
    live.access.lock().admit(guest, newest);
    Ok(())
}

/// Fails when the user has sent `guest` away since it was let in.
fn still_welcome(state: &SharedStudioState, live: &Live, guest: &Guest) -> Result<()> {
    let setting = state.lock().settings.agent_access;
    let access = live.access.lock();
    match access.allows(setting, guest) {
        Some(true) => Ok(()),
        _ => bail!("{}", access.refusal(setting)),
    }
}

// ------------------------------------------------------------------- socket

/// The user's folder for sockets. Programs that start an MCP server often pass
/// on little of the environment, so it may have to be found without it.
fn session_dir(named: Option<PathBuf>) -> Option<PathBuf> {
    let uid = unsafe { libc::getuid() };
    let usual = PathBuf::from(format!("/run/user/{uid}"));
    let is_mine = |d: &PathBuf| d.metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid);
    named.filter(|d| d.is_dir()).or(Some(usual).filter(is_mine))
}

/// Where the socket and the pictures are.
pub fn runtime_path() -> PathBuf {
    let base = match session_dir(std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)) {
        // The part of it that all instances of a Flatpak share.
        Some(dir) => match std::env::var("FLATPAK_ID") {
            Ok(id) => dir.join("app").join(id),
            Err(_) => dir,
        },
        None => crate::bundled::cache_dir(),
    };
    base.join("hypergsr")
}

/// The same, made sure to be a folder that only this user can look into.
pub fn runtime_dir() -> Option<PathBuf> {
    let dir = runtime_path();
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
    Some(dir)
}

pub fn connect() -> Result<UnixStream> {
    UnixStream::connect(runtime_path().join("agent.sock")).context("HyperGSR is not running")
}

/// Whether the socket is this recorder's own.
static SERVING: AtomicBool = AtomicBool::new(false);
/// More connections than agents need. Each costs a thread.
const CONNECTIONS: usize = 32;
/// Nobody takes longer to send the first request. One that says nothing is
/// let go.
const SILENCE: Duration = Duration::from_secs(10);

/// Listens for agents until the recorder quits.
pub fn serve(state: &SharedStudioState) {
    let Some(path) = runtime_dir().map(|d| d.join("agent.sock")) else { return };
    if UnixStream::connect(&path).is_ok() {
        eprintln!("[HyperGSR] another HyperGSR already takes requests from AI agents");
        return;
    }
    clean_up();
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) => return eprintln!("[HyperGSR] AI agents cannot connect: {err}"),
    };
    SERVING.store(true, Ordering::Relaxed);
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    let state = state.clone();
    std::thread::spawn(move || {
        let open = Arc::new(AtomicUsize::new(0));
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                // Out of file handles, say: that passes.
                std::thread::sleep(Duration::from_millis(200));
                continue;
            };
            let (state, open) = (state.clone(), open.clone());
            if open.fetch_add(1, Ordering::Relaxed) >= CONNECTIONS {
                open.fetch_sub(1, Ordering::Relaxed);
                let _ = writeln!(stream, "{}", json!({ "error": "too many connections; close some first" }));
                continue;
            }
            std::thread::spawn(move || {
                let _ = converse(stream, &state);
                open.fetch_sub(1, Ordering::Relaxed);
            });
        }
    });
}

/// Leaves nothing behind.
pub fn close() {
    if SERVING.swap(false, Ordering::Relaxed) {
        clean_up();
    }
}

/// Removes the socket and every picture, also those a crash left there.
fn clean_up() {
    for file in runtime_dir().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten() {
        let name = file.file_name();
        let name = name.to_string_lossy();
        if name == "agent.sock" || name == "camera.jpg" || name.starts_with("look-") {
            let _ = std::fs::remove_file(file.path());
        }
    }
}

#[derive(Deserialize)]
struct Request {
    tool: String,
    #[serde(default)]
    args: Value,
    #[serde(default)]
    client: String,
}

/// Bytes in a request. The longest script fits several times over.
const LONGEST_REQUEST: u64 = 1 << 20;

/// The next line, or `None` in its place when it is too long. The rest of
/// such a line is read, too: it is not the next request.
fn next_request(from: &mut impl BufRead) -> std::io::Result<Option<Option<Vec<u8>>>> {
    let (mut line, mut whole) = (Vec::new(), true);
    loop {
        line.clear();
        if from.by_ref().take(LONGEST_REQUEST).read_until(b'\n', &mut line)? == 0 {
            return Ok((!whole).then_some(None));
        }
        if line.ends_with(b"\n") || (line.len() as u64) < LONGEST_REQUEST {
            return Ok(Some(whole.then_some(line)));
        }
        whole = false;
    }
}

fn converse(stream: UnixStream, state: &SharedStudioState) -> Result<()> {
    // One that does not read its answers is let go.
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    stream.set_read_timeout(Some(SILENCE))?;
    let program = program_of(&stream);
    let mut answers = stream.try_clone()?;
    let mut requests = BufReader::new(stream);
    while let Some(line) = next_request(&mut requests)? {
        let answer = match line.map(|l| serde_json::from_slice::<Request>(&l)) {
            Some(Ok(r)) => {
                let guest = Guest { name: shown_name(&r.client), program: program.clone() };
                answer(state, &guest, &r, &answers)
            }
            Some(Err(err)) => json!({ "error": format!("not a request: {err}") }),
            None => json!({ "error": "the request is longer than a megabyte" }),
        };
        answers.write_all(format!("{answer}\n").as_bytes())?;
        // One that was let in may be quiet for as long as they speak.
        if answer.get("ok").is_some() {
            answers.set_read_timeout(None)?;
        }
    }
    Ok(())
}

fn answer(state: &SharedStudioState, guest: &Guest, request: &Request, from: &UnixStream) -> Value {
    let deadline = Instant::now() + PATIENCE;
    let live = state.lock().live.clone();
    // What happens from here on is news to the client.
    let seq = live.seq();
    let work = || {
        if !TOOLS.contains(&request.tool.as_str()) {
            bail!("there is no tool called {}; there are {}", request.tool, TOOLS.join(", "));
        }
        authorize(state, &live, guest, deadline, from)?;
        let call = Call { state, live: &live, guest, deadline };
        let done = std::panic::AssertUnwindSafe(|| call.run(&request.tool, &request.args));
        let ok = std::panic::catch_unwind(done)
            .unwrap_or_else(|_| Err(anyhow::anyhow!("HyperGSR hit an internal error")))?;
        // Sent away in the meantime: what was seen and heard stays here.
        still_welcome(state, &live, guest)?;
        Ok(ok)
    };
    match work() {
        Ok(ok) => json!({ "ok": ok, "seq": seq }),
        Err(err) => json!({ "error": format!("{err:#}"), "seq": seq }),
    }
}

/// Runs `work` where windows can be touched, and waits for its result.
fn on_island<T: Send + 'static>(
    work: impl FnOnce(&gtk4::Application) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    // Whoever is first: doing it once the caller has given up would come as a surprise.
    let taken = Arc::new(AtomicBool::new(false));
    let mine = taken.clone();
    glib::timeout_add_once(Duration::ZERO, move || {
        if !mine.swap(true, Ordering::Relaxed) {
            let app = gio::Application::default().and_downcast::<gtk4::Application>();
            let _ = tx.send(app.context("HyperGSR is closing").and_then(|app| work(&app)));
        }
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Err(_) if taken.swap(true, Ordering::Relaxed) => rx.recv_timeout(PATIENCE).context("HyperGSR did not answer")?,
        Err(_) => bail!("HyperGSR is not responding, so this was not done"),
        Ok(result) => result,
    }
}

// -------------------------------------------------------------------- tools

/// Every tool there is; `mcp` describes them.
pub const TOOLS: [&str; 14] = [
    "status", "check", "setup", "script", "record", "wait", "layout", "retake", "note", "mark", "look", "recordings",
    "transcript", "edit",
];

/// One call of an agent.
struct Call<'a> {
    state: &'a SharedStudioState,
    live: &'a Arc<Live>,
    guest: &'a Guest,
    /// When the client gives up on it.
    deadline: Instant,
}

impl Call<'_> {
    fn run(&self, tool: &str, args: &Value) -> Result<Value> {
        let args = match args {
            Value::Null => Map::new(),
            Value::Object(map) => map.clone(),
            _ => bail!("arguments have to be a JSON object"),
        };
        refuse_unknown(tool, &args)?;
        let (state, live, args) = (self.state, self.live, Args(args));
        match tool {
            "status" => Ok(status(state, live)),
            "check" => check(state, live, &args),
            "setup" => setup(state, &args),
            "script" => script(state, live, &args),
            "record" => record(state, &args),
            "wait" => wait(self, &args),
            "layout" => layout(state, &args),
            "retake" => retake(self, &args),
            "note" => note(self, &args),
            "mark" => mark(state, &args),
            "look" => look(state, &args),
            "recordings" => recordings(state),
            "transcript" => transcript(self, &args),
            _ => edit_recording(state, &args),
        }
    }

    /// Lets the speaker finish: text that appears in the middle of a line
    /// makes them stumble. Not longer than `patience`.
    fn let_finish(&self, patience: Duration) -> Result<()> {
        let deadline = self.deadline.min(Instant::now() + patience);
        while Instant::now() < deadline && self.live.voice().is_some_and(|v| v.speaking || v.quiet_sec < 0.3) {
            std::thread::sleep(Duration::from_millis(40));
        }
        still_welcome(self.state, self.live, self.guest)
    }
}

/// An argument that `tool` does not have. Passed over in silence, something
/// else would be done than was meant.
fn refuse_unknown(tool: &str, args: &Map<String, Value>) -> Result<()> {
    let tools = crate::mcp::tools();
    let known = tools.iter().find(|t| t["name"] == tool).and_then(|t| t["inputSchema"]["properties"].as_object());
    let known: Vec<&str> = known.into_iter().flatten().map(|(name, _)| name.as_str()).collect();
    let Some(unknown) = args.keys().find(|k| !known.contains(&k.as_str())) else { return Ok(()) };
    if known.is_empty() {
        bail!("{tool} takes no arguments");
    }
    bail!("{tool} has no argument called {unknown}; it has {}", known.join(", "));
}

/// Arguments of a call, with errors an agent can act on.
struct Args(Map<String, Value>);

impl Args {
    fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|v| !v.is_null())
    }

    fn text(&self, key: &str) -> Result<Option<&str>> {
        self.get(key).map(|v| v.as_str().with_context(|| format!("{key} has to be text"))).transpose()
    }

    fn number(&self, key: &str) -> Result<Option<f64>> {
        self.get(key)
            .map(|v| v.as_f64().filter(|n| n.is_finite()).with_context(|| format!("{key} has to be a number")))
            .transpose()
    }

    fn flag(&self, key: &str) -> Result<Option<bool>> {
        self.get(key).map(|v| v.as_bool().with_context(|| format!("{key} has to be true or false"))).transpose()
    }

    /// One of `choices`, by name.
    fn choice<T: Copy>(&self, key: &str, choices: &[(&str, T)]) -> Result<Option<T>> {
        let Some(name) = self.text(key)? else { return Ok(None) };
        choices.iter().find(|c| c.0.eq_ignore_ascii_case(name.trim())).map(|c| Some(c.1)).with_context(|| {
            let names: Vec<&str> = choices.iter().map(|c| c.0).collect();
            format!("{key} has to be one of: {}", names.join(", "))
        })
    }

    /// `[[from, to], …]` in seconds.
    fn spans(&self, key: &str) -> Result<Vec<Span>> {
        let Some(value) = self.get(key) else { return Ok(Vec::new()) };
        let spans: Vec<Span> = serde_json::from_value(value.clone())
            .with_context(|| format!("{key} has to be a list of [from, to] in seconds"))?;
        if spans.iter().any(|(a, b)| !a.is_finite() || !b.is_finite() || *a < 0.0 || b <= a) {
            bail!("{key}: each part has to end after it begins");
        }
        Ok(spans)
    }
}

const LAYOUTS: [(&str, CameraLayout); 5] = [
    ("bubble", CameraLayout::Bubble),
    ("card", CameraLayout::Card),
    ("split", CameraLayout::Split),
    ("camera", CameraLayout::Full),
    ("screen", CameraLayout::Hidden),
];
const PACES: [(&str, Pace); 3] = [("off", Pace::Off), ("natural", Pace::Natural), ("tight", Pace::Tight)];
const SOUNDS: [(&str, AudioMode); 4] = [
    ("off", AudioMode::Off),
    ("system", AudioMode::System),
    ("microphone", AudioMode::Microphone),
    ("both", AudioMode::Both),
];
const CAMERAS: [(&str, Webcam); 3] = [("off", Webcam::Off), ("left", Webcam::Left), ("right", Webcam::Right)];
const BLURS: [(&str, RoomBlur); 3] = [("off", RoomBlur::Off), ("soft", RoomBlur::Soft), ("strong", RoomBlur::Strong)];
const SOURCES: [(&str, CaptureSource); 3] =
    [("screen", CaptureSource::Screen), ("window", CaptureSource::Window), ("area", CaptureSource::Region)];

fn name_of<T: PartialEq + Copy>(choices: &[(&'static str, T)], value: T) -> &'static str {
    choices.iter().find(|c| c.1 == value).map_or("", |c| c.0)
}

fn seconds(t: f64) -> f64 {
    (t * 100.0).round() / 100.0
}

fn background_name(kind: &BackgroundKind) -> &str {
    match kind {
        BackgroundKind::None => "none",
        BackgroundKind::Preset(i) => PRESETS.get(*i).map_or("none", |p| p.name),
        BackgroundKind::Image(_) => "own image",
    }
}

fn background(args: &Args) -> Result<Option<BackgroundKind>> {
    let mut choices = vec![("none", None)];
    choices.extend(PRESETS.iter().enumerate().map(|(i, p)| (p.name, Some(i))));
    Ok(args.choice("background", &choices)?.map(|i| i.map_or(BackgroundKind::None, BackgroundKind::Preset)))
}

fn status(state: &SharedStudioState, live: &Live) -> Value {
    let (line, lines) = live.progress();
    let (voice, pace) = (live.voice(), live.pace());
    let cameras: Vec<String> = crate::webcam::devices().into_iter().map(|c| c.name).collect();
    let chosen = state.lock().settings.webcam_name.clone();
    let camera = crate::webcam::device(chosen.as_deref()).map(|c| c.name);
    let transcribes = crate::transcribe::available() && !live.is_lost();
    let g = state.lock();
    let s = &g.settings;
    let mut out = json!({
        "recorder": g.phase(),
        "camera": {
            // It may have been unplugged in the middle of a take.
            "on": if g.is_recording() { g.camera_is_recorded() } else { s.webcam != Webcam::Off },
            "name": camera,
            "layout": g.scene().name(),
            "side": name_of(&CAMERAS, s.webcam),
            "blur": name_of(&BLURS, s.room_blur),
            "follow_face": s.follow_face,
        },
        "sound": name_of(&SOUNDS, s.audio),
        "source": name_of(&SOURCES, s.source),
        "countdown": s.countdown_sec,
        "background": background_name(&s.background.kind),
        "auto_zoom": s.auto_zoom,
        "cut_pauses": name_of(&PACES, s.cut_pauses),
        "teleprompter": {
            "open": crate::prompter::is_open(),
            "script_lines": lines,
            "next_line": line,
            "words_per_minute": pace.map_or(f64::from(s.prompter_wpm), f64::round),
        },
        "transcribes": transcribes,
        "last_recording": g.last_recording.as_ref().map(|p| p.display().to_string()),
        "folder": g.videos_dir.display().to_string(),
    });
    if cameras.len() > 1 {
        out["camera"]["to_choose_from"] = cameras.into();
    }
    if g.is_recording() {
        out["time"] = seconds(f64::from(g.recording_elapsed_sec())).into();
        out["screen_visible_in_video"] = g.screen_is_in_video().into();
    }
    if let Some(v) = voice {
        out["voice"] = json!({
            "speaking": v.speaking,
            "silent_for": seconds(v.quiet_sec),
            "level_db": v.voice.round(),
            "noise_db": v.floor.round(),
        });
    }
    if let Some(err) = &g.last_error {
        out["last_error"] = err.as_str().into();
    }
    out
}

/// A picture file for an answer; the oldest ones are overwritten.
fn new_picture() -> Result<PathBuf> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed) % PICTURES;
    Ok(runtime_dir().context("there is no folder for pictures")?.join(format!("look-{n}.jpg")))
}

const PICTURES: u32 = 8;

fn check(state: &SharedStudioState, live: &Live, args: &Args) -> Result<Value> {
    if state.lock().is_recording() {
        bail!("a recording is running; use status and look instead");
    }
    let time = Duration::from_secs_f64(args.number("seconds")?.unwrap_or(10.0).clamp(3.0, 20.0));
    let names = crate::follow::names(&live.script());
    let settings = state.lock().settings.clone();
    // They cannot know otherwise when it begins to listen.
    show_note(state, "Say your first line now", time.as_secs_f64())?;
    let found = crate::camera_check::check(time, names, settings);
    show_note(state, "Thanks, got it", 1.5)?;
    let mut out = json!({ "microphone": found.microphone, "heard": found.heard });
    match found.picture {
        Ok((jpeg, advice)) => {
            let path = new_picture()?;
            std::fs::write(&path, jpeg)?;
            out["camera"] = advice.into();
            out["picture"] = path.display().to_string().into();
        }
        Err(why) => out["camera"] = why.into(),
    }
    Ok(out)
}

/// The whole name of the camera that is meant by `name`.
fn camera_called(name: &str) -> Result<String> {
    let names: Vec<String> = crate::webcam::devices().into_iter().map(|c| c.name).collect();
    let meant = |n: &&String| n.to_lowercase().contains(&name.trim().to_lowercase());
    let found = names.iter().find(|n| *n == name).or_else(|| names.iter().find(meant)).cloned();
    found.with_context(|| match names.is_empty() {
        true => "no camera was found".to_string(),
        false => format!("there is no camera called {name:?}, only {}", names.join(", ")),
    })
}

fn setup(state: &SharedStudioState, args: &Args) -> Result<Value> {
    // All or nothing: read everything before changing anything.
    let camera = args.choice("camera", &CAMERAS)?;
    let camera_name = args.text("camera_name")?.map(camera_called).transpose()?;
    let blur = args.choice("blur", &BLURS)?;
    let follow_face = args.flag("follow_face")?;
    let start_layout = args.choice("layout", &LAYOUTS[..4])?;
    let sound = args.choice("sound", &SOUNDS)?;
    let source = args.choice("source", &SOURCES)?;
    let countdown = args.number("countdown")?;
    let background = background(args)?;
    let cut_pauses = args.choice("cut_pauses", &PACES)?;
    let auto_zoom = args.flag("auto_zoom")?;
    let hide_bar = args.flag("hide_bar")?;
    let fps = args.number("fps")?;
    let quality = args.choice("quality", &[("compact", Quality::Standard), ("high", Quality::High)])?;
    if camera.is_some_and(|c| c != Webcam::Off) && crate::webcam::device(None).is_none() {
        bail!("no camera was found");
    }
    keep_blur(blur, state.lock().settings.room_blur)?;
    if source == Some(CaptureSource::Region) && state.lock().settings.region.is_none() {
        bail!("no area has been drawn yet; ask the user to choose one in HyperGSR under Studio, Area");
    }
    let recording = {
        crate::studio_panel::update(state, |s| {
            s.webcam = camera.unwrap_or(s.webcam);
            if camera_name.is_some() {
                s.webcam_name = camera_name;
            }
            s.room_blur = blur.unwrap_or(s.room_blur);
            s.follow_face = follow_face.unwrap_or(s.follow_face);
            s.camera_layout = start_layout.unwrap_or(s.camera_layout);
            s.audio = sound.unwrap_or(s.audio);
            s.source = source.unwrap_or(s.source);
            s.countdown_sec = countdown.map_or(s.countdown_sec, |c| c.clamp(0.0, 10.0) as u32);
            if let Some(kind) = background {
                s.background.kind = kind;
            }
            s.cut_pauses = cut_pauses.unwrap_or(s.cut_pauses);
            s.auto_zoom = auto_zoom.unwrap_or(s.auto_zoom);
            s.hide_while_recording = hide_bar.unwrap_or(s.hide_while_recording);
            s.fps = fps.map_or(s.fps, |f| if f <= 30.0 { 30 } else { 60 });
            s.quality = quality.unwrap_or(s.quality);
        });
        let mut g = state.lock();
        g.settings_changes += 1;
        g.is_recording()
    };
    let live = state.lock().live.clone();
    let mut out = status(state, &live);
    if recording {
        out["note"] = "The running recording keeps its settings; these are for the next one.".into();
    }
    Ok(out)
}

/// An agent may blur the room more, never less: its own pictures show the
/// room as the user has it.
fn keep_blur(asked: Option<RoomBlur>, now: RoomBlur) -> Result<()> {
    if asked.is_some_and(|b| b < now) {
        bail!(
            "nothing was done: only the user can blur their room less than it is, which is {}. Ask them to change it \
             in HyperGSR",
            name_of(&BLURS, now)
        );
    }
    Ok(())
}

/// Bytes in a script: two hours of talking.
const LONGEST_SCRIPT: usize = 100_000;

fn script(state: &SharedStudioState, live: &Arc<Live>, args: &Args) -> Result<Value> {
    let text = args.text("text")?.map(crate::prompter::tidy);
    // A script is there to be read. During a recording a new window might be in
    // the video, so then it takes a word.
    let idle = state.lock().phase() == Phase::Idle;
    let show = args.flag("show")?.or((text.is_some() && idle).then_some(true));
    let pace = args.number("words_per_minute")?;
    let line = args.number("line")?.map(|l| l.max(1.0) as usize);
    if text.as_ref().is_some_and(|t| t.trim().is_empty()) {
        bail!("the script is empty");
    }
    if text.as_ref().is_some_and(|t| t.len() > LONGEST_SCRIPT) {
        bail!("the script is too long for the teleprompter; send the part that is recorded next");
    }
    let lines = text.as_ref().map_or_else(|| live.progress().1, |t| t.lines().count());
    if let Some(line) = line.filter(|l| *l > lines) {
        bail!("there is no line {line}; the script has {lines}");
    }
    if let Some(wpm) = pace {
        let mut g = state.lock();
        g.settings.prompter_wpm = (wpm as u32).clamp(60, 260);
        g.settings.save();
    }
    if text.is_some() || show.is_some() {
        let st = state.clone();
        on_island(move |app| {
            if let Some(text) = &text {
                crate::prompter::set_script(&st, text)?;
            }
            match show {
                Some(true) => crate::prompter::open(app, &st),
                Some(false) => {
                    crate::prompter::close();
                }
                None => {}
            }
            Ok(())
        })?;
    }
    if let Some(line) = line {
        live.go_to_line(line - 1);
    }
    // As the teleprompter has it: with numbers, which the other tools use.
    let text = live.script();
    if text.trim().is_empty() {
        return Ok(json!({ "open": crate::prompter::is_open(), "lines": "", "next": "There is no script yet; send one as text." }));
    }
    let numbered: Vec<String> = text.lines().enumerate().map(|(i, l)| format!("{}: {l}", i + 1)).collect();
    let words: usize = crate::follow::tokens(&text).len();
    let measured = live.pace();
    let wpm = measured.unwrap_or_else(|| f64::from(state.lock().settings.prompter_wpm));
    Ok(json!({
        "open": crate::prompter::is_open(),
        "lines": numbered.join("\n"),
        "words": words,
        "reading_time": (words as f64 * 60.0 / wpm).round(),
    }))
}

/// Presses the record button, which starts or stops. The user or another
/// agent may have pressed it since the caller looked, and then it would do the
/// opposite of what was asked for: it is only pressed in one of `phases`.
fn press_record(state: &SharedStudioState, phases: &'static [Phase]) -> Result<()> {
    let st = state.clone();
    on_island(move |app| {
        let phase = st.lock().phase();
        if !phases.contains(&phase) {
            bail!("nothing was done, the recorder is {} by now", phase_name(phase));
        }
        ActionGroupExt::activate_action(app, "toggle-record", None);
        Ok(())
    })
}

fn phase_name(phase: Phase) -> String {
    json!(phase).as_str().unwrap_or("busy").to_string()
}

fn record(state: &SharedStudioState, args: &Args) -> Result<Value> {
    let action = args.text("action")?.context("action has to be start, pause, resume, or stop")?;
    let phase = state.lock().phase();
    match (action, phase) {
        ("start", Phase::Idle) => {
            if state.lock().replay_active() {
                bail!("instant replay is running; ask the user to stop it first");
            }
            state.lock().last_error = None;
            // One that was just cancelled takes a moment to let go of the screen and the camera.
            let patience = Instant::now() + Duration::from_secs(8);
            let mut pressed = false;
            loop {
                match press_record(state, &[Phase::Idle]) {
                    // It was only slow to begin.
                    Err(_) if pressed && state.lock().phase() != Phase::Idle => break,
                    done => done?,
                }
                pressed = true;
                let (phase, error) = {
                    let g = state.lock();
                    (g.phase(), g.last_error.clone())
                };
                match error {
                    _ if phase != Phase::Idle => break,
                    Some(err) => bail!("the recording did not start: {err}"),
                    None if Instant::now() > patience => bail!("the recording did not start; try again in a few seconds"),
                    None => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        }
        ("start", Phase::Saving) => bail!("the last recording is still being saved; wait for \"saved\", then start"),
        ("start", Phase::Paused | Phase::Interrupted) => bail!("a recording is paused; use resume to go on with it"),
        ("start", _) => bail!("a recording is already running"),
        ("pause", Phase::Recording) => {
            state.lock().toggle_pause();
        }
        ("resume", Phase::Paused) => {
            state.lock().toggle_pause();
        }
        ("resume", Phase::Interrupted) => state.lock().resume_recording()?,
        ("stop", Phase::Idle | Phase::Saving) => bail!("nothing is being recorded"),
        ("stop", _) => {
            press_record(state, &[Phase::Starting, Phase::Countdown, Phase::Recording, Phase::Paused, Phase::Interrupted])?
        }
        ("pause" | "resume", _) => bail!("the recorder is {}", phase_name(phase)),
        _ => bail!("action has to be start, pause, resume, or stop"),
    }
    let g = state.lock();
    let phase = g.phase();
    let next = match (action, phase) {
        ("start", _) => {
            "Wait for the recorder to be \"recording\". The desktop may first ask the user which screen to share, \
             and a countdown may run."
        }
        ("stop", Phase::Saving) => "Wait for \"saved\"; it has the file.",
        ("stop", _) => "It was stopped before the countdown ended, so there is no video.",
        _ => "",
    };
    let mut out = json!({ "recorder": phase, "next": next });
    if matches!(phase, Phase::Recording | Phase::Paused) {
        out["time"] = seconds(f64::from(g.recording_elapsed_sec())).into();
    }
    Ok(out)
}

fn wait(call: &Call, args: &Args) -> Result<Value> {
    let (state, live) = (call.state, call.live);
    let (newest, before) = (live.seq(), live.access.lock().before(call.guest));
    let time = Duration::from_secs_f64(args.number("seconds")?.unwrap_or(45.0).clamp(0.0, PATIENCE.as_secs_f64()))
        .min(call.deadline.saturating_duration_since(Instant::now()));
    let every = args.flag("every_line")?.unwrap_or(false);
    // A number they cannot have yet is from before the recorder was restarted.
    let after = args.number("after")?.map_or(newest, |a| a.max(0.0) as u64);
    let after = if after > newest { 0 } else { after }.max(before.min(newest));
    let events = live.wait(after, time, every);
    // Waiting is being at work.
    if let Some(last) = live.access.lock().last.as_mut() {
        last.1 = Instant::now();
    }
    let next = events.last().map_or(after.min(live.seq()), |e| e.seq);
    let (line, _) = live.progress();
    let g = state.lock();
    let mut out = json!({ "events": events, "after": next, "recorder": g.phase(), "next_line": line });
    if g.is_recording() {
        out["time"] = seconds(f64::from(g.recording_elapsed_sec())).into();
    }
    Ok(out)
}

fn layout(state: &SharedStudioState, args: &Args) -> Result<Value> {
    let to = args.choice("to", &LAYOUTS)?.context("to has to be one of: bubble, card, split, camera, screen")?;
    let mut g = state.lock();
    if g.has_scenes() {
        g.set_scene(to);
        return Ok(json!({ "layout": to.name(), "time": seconds(f64::from(g.recording_elapsed_sec())) }));
    }
    if g.is_recording() {
        bail!("this recording has no camera, so there is no layout to change");
    }
    if to == CameraLayout::Hidden {
        bail!("a recording cannot start without the camera in view; turn it off with setup instead");
    }
    g.settings.camera_layout = to;
    g.settings.save();
    g.settings_changes += 1;
    Ok(json!({ "layout": to.name(), "from": "the start of the next recording" }))
}

fn show_note(state: &SharedStudioState, text: &str, time: f64) -> Result<&'static str> {
    let (st, text) = (state.clone(), text.to_string());
    on_island(move |app| Ok(crate::agent_ui::show_note(app, &st, &text, time)))?.context(
        "the speaker did not see this: the screen is being recorded, so it would be in the video. Open the \
         teleprompter with script, or pause first",
    )
}

/// Text for the speaker: on one line, and not longer than can be read.
fn one_line(text: &str, longest: usize) -> String {
    let text = text.replace(|c: char| c.is_control() && !c.is_whitespace(), "");
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(longest) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line,
    }
}

fn note(call: &Call, args: &Args) -> Result<Value> {
    let text = one_line(args.text("text")?.unwrap_or(""), 160);
    if text.is_empty() {
        bail!("the note has no text");
    }
    // Long enough to read it twice.
    let time = args.number("seconds")?.unwrap_or(2.5 + text.len() as f64 * 0.09).clamp(1.5, 30.0);
    call.let_finish(Duration::from_secs(8))?;
    Ok(json!({ "shown": show_note(call.state, &text, time)? }))
}

fn retake(call: &Call, args: &Args) -> Result<Value> {
    let (state, live) = (call.state, call.live);
    let phase = state.lock().phase();
    if !matches!(phase, Phase::Recording | Phase::Paused) {
        bail!("nothing is being recorded");
    }
    let line = args.number("line")?.map(|l| (l.max(1.0) as usize) - 1);
    let reason = one_line(args.text("reason")?.unwrap_or(""), 120);
    let text = live.script();
    let from = line.and_then(|l| text.lines().nth(l)).unwrap_or("").trim();
    if line.is_some() && (from.is_empty() || crate::follow::cue(from).is_some()) {
        bail!("that line of the script is not read out; script lists them with their numbers");
    }
    call.let_finish(Duration::from_secs(8))?;
    let beginning: Vec<&str> = from.split_whitespace().take(5).collect();
    let note = match (reason.as_str(), beginning.is_empty()) {
        ("", true) => "Say that again, please".to_string(),
        ("", false) => format!("Again from: {}…", beginning.join(" ")),
        (why, true) => format!("Once more: {why}"),
        (why, false) => format!("{why}. Again from: {}…", beginning.join(" ")),
    };
    let shown = show_note(state, &note, 8.0)?;
    if let Some(line) = line {
        live.ask_for_line(line);
    }
    Ok(json!({
        "shown": shown,
        "note": if line.is_some() && live.understands() {
            "When they have read that line again, the new try stays and those before it are cut from the video, \
             however good they were. If they do not, or use quite other words, nothing is cut: look at the \
             transcript afterwards."
        } else {
            "Without a line of the script the recorder cannot tell which try to keep; cut the first one with edit, \
             or ask them to say \"retake\" before they repeat it."
        },
    }))
}

fn mark(state: &SharedStudioState, args: &Args) -> Result<Value> {
    let label = one_line(args.text("label")?.unwrap_or("mark"), 120);
    let mut g = state.lock();
    let t = seconds(f64::from(g.recording_elapsed_sec()));
    if !g.mark(label) {
        bail!("nothing is being recorded");
    }
    Ok(json!({ "time": t }))
}

fn look(state: &SharedStudioState, args: &Args) -> Result<Value> {
    let what = args.choice("what", &[("camera", 0), ("screen", 1), ("video", 2)])?.unwrap_or(0);
    let (camera, screen, recording, private, resumed, blur) = {
        let g = state.lock();
        let (camera, screen) = g.live_files();
        (camera, screen, g.is_recording(), g.is_private(), g.resumed(), g.live_blur())
    };
    let in_pause = || {
        anyhow::anyhow!(
            "the recording is paused, and what the {} shows in a pause is private. Look when they have gone on; a \
             note can ask them to",
            if what == 0 { "camera" } else { "screen" }
        )
    };
    if private && what != 2 {
        return Err(in_pause());
    }
    let picture = new_picture()?;
    let mut out = json!({ "picture": picture.display().to_string() });
    match what {
        0 if !recording => {
            show_note(state, "Taking a picture with your camera", 3.0)?;
            // The camera needs a moment to get used to the light.
            let settings = state.lock().settings.clone();
            let (jpeg, advice) =
                crate::camera_check::picture(Duration::from_millis(1800), &settings).map_err(anyhow::Error::msg)?;
            std::fs::write(&picture, jpeg)?;
            out["camera"] = advice.into();
        }
        0 => {
            let shot = camera.context(
                "there is no picture of the camera in this recording; it is off, or the recording was started \
                 before you were allowed to see it",
            )?;
            // The picture there may be one from the pause still.
            let taken = std::fs::metadata(&shot).and_then(|m| m.modified())?;
            if resumed.0.is_some_and(|at| taken < at + CAMERA_LAG) {
                bail!("the recording has only just gone on; look again in a few seconds");
            }
            if blur == RoomBlur::Off {
                std::fs::copy(shot, &picture)?;
            } else {
                let jpeg = crate::camera_check::without_room(&shot, blur).map_err(anyhow::Error::msg)?;
                std::fs::write(&picture, jpeg)?;
            }
        }
        1 => {
            let capture = screen.context("the screen can only be seen while it is being recorded")?;
            let not_before = if resumed.1 > 0.0 { resumed.1 + SCREEN_LAG } else { 0.0 };
            crate::look::at_capture(&capture, &picture, not_before)?;
            let note = "The newest that is written: a few seconds old, up to 15 when the computer is busy. Without the \
                        camera.";
            out["note"] = note.into();
        }
        _ => {
            let file = recording_file(state, args)?;
            let take = Take::open(&file)?;
            let at = args.number("at")?.unwrap_or(0.0).max(0.0);
            if at > take.duration + 0.05 {
                bail!("that is past its end; it is {} s long", seconds(take.duration));
            }
            let cuts = take.saved_cuts();
            // Its very last moment has no picture any more.
            let shown = in_video(&cuts, at).min(in_video(&cuts, take.duration) - 0.1).max(0.0);
            crate::look::at_video(&file, shown, &picture)?;
            out["file"] = file.display().to_string().into();
            if cuts.iter().any(|c| c.0 <= at && at < c.1) {
                out["note"] = "That moment is cut from the video. This is what the video shows in its place.".into();
            }
        }
    }
    // A pause may have begun while the picture was taken.
    if what != 2 {
        let g = state.lock();
        if g.is_private() || g.resumed() != resumed {
            let _ = std::fs::remove_file(&picture);
            return Err(in_pause());
        }
    }
    Ok(out)
}

/// The camera's picture is renewed every second, and is up to a second old
/// when it is written; this leaves one more to spare.
const CAMERA_LAG: Duration = Duration::from_secs(3);
/// Seconds between what a screen shows and when its picture is stamped.
const SCREEN_LAG: f64 = 0.25;

// ---------------------------------------------------------- after the take

/// The recording a call is about: the named one, or the last one. Only
/// HyperGSR's own files; whatever else is in the folder is private.
fn recording_file(state: &SharedStudioState, args: &Args) -> Result<PathBuf> {
    let (dir, last) = {
        let g = state.lock();
        (g.videos_dir.clone(), g.last_recording.clone())
    };
    let Some(name) = args.text("file")? else {
        return last
            .filter(|p| p.is_file())
            .or_else(|| crate::gui::latest_recording(&dir))
            .context("there is no recording yet");
    };
    let file = own_recording(&dir, name).context("there is no such recording; recordings lists them")?;
    Ok(file)
}

/// Where take time `t` is in a video without `cuts`.
fn in_video(cuts: &[Span], t: f64) -> f64 {
    t - cuts.iter().map(|c| (t.min(c.1) - c.0).max(0.0)).sum::<f64>()
}

fn own_recording(dir: &Path, name: &str) -> Option<PathBuf> {
    let file = dir.join(name).canonicalize().ok()?;
    let name = file.file_name()?.to_str()?;
    // Not what a recording is made from while it is being saved.
    let video = ["mp4", "webm", "gif"].iter().any(|e| file.extension().is_some_and(|x| x == *e));
    let own = video && name.starts_with("HyperGSR_") && !name.contains(".capture.");
    (own && file.parent()? == dir.canonicalize().ok()? && file.is_file()).then_some(file)
}

fn recordings(state: &SharedStudioState) -> Result<Value> {
    let dir = state.lock().videos_dir.clone();
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| own_recording(&dir, n).is_some()))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    files.sort_by_key(|(when, _)| std::cmp::Reverse(*when));
    let list: Vec<Value> = files
        .iter()
        .take(12)
        .map(|(when, file)| {
            json!({
                "file": file.file_name().map(|n| n.to_string_lossy()),
                "saved": chrono::DateTime::<chrono::Local>::from(*when).format("%Y-%m-%d %H:%M").to_string(),
                "megabytes": file.metadata().map_or(0, |m| m.len().div_ceil(1 << 20)),
                "original_kept": crate::project::find(file).is_some(),
            })
        })
        .collect();
    Ok(json!({ "folder": dir.display().to_string(), "recordings": list }))
}

/// The transcript that was made last, or is being made. A long recording takes
/// longer than a call may last: the next call finds it here.
struct Reading {
    file: PathBuf,
    saved: Option<std::time::SystemTime>,
    lines: Mutex<Option<std::result::Result<Vec<Phrase>, String>>>,
    finished: Condvar,
}

static READING: Mutex<Option<Arc<Reading>>> = Mutex::new(None);

/// What is said in `take`, or `None` when that is not known by `deadline`.
fn lines_of(take: Take, hint: String, deadline: Instant) -> Result<Option<Vec<Phrase>>> {
    let saved = std::fs::metadata(&take.file).and_then(|m| m.modified()).ok();
    let mut last = READING.lock();
    let reading = match last.as_ref() {
        Some(r) if r.file == take.file && r.saved == saved => r.clone(),
        // One at a time: each takes half of the processor.
        Some(r) if r.lines.lock().is_none() => bail!("another recording is being transcribed; try again in a minute"),
        _ => {
            let file = take.file.clone();
            let reading = Arc::new(Reading { file, saved, lines: Mutex::new(None), finished: Condvar::new() });
            let work = reading.clone();
            std::thread::spawn(move || {
                let lines = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| take.transcript(&hint)))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("HyperGSR hit an internal error")));
                *work.lines.lock() = Some(lines.map_err(|err| format!("{err:#}")));
                work.finished.notify_all();
            });
            last.insert(reading).clone()
        }
    };
    drop(last);
    let mut lines = reading.lines.lock();
    while lines.is_none() {
        if reading.finished.wait_until(&mut lines, deadline).timed_out() {
            return Ok(None);
        }
    }
    match lines.clone().expect("it is finished") {
        Ok(lines) => Ok(Some(lines)),
        Err(why) => {
            drop(lines);
            // It may work the next time.
            READING.lock().take_if(|r| Arc::ptr_eq(r, &reading));
            bail!("it cannot be transcribed: {why}")
        }
    }
}

/// Characters of a transcript in one answer. Clients put longer ones aside.
const LONGEST_ANSWER: usize = 40_000;

fn transcript(call: &Call, args: &Args) -> Result<Value> {
    let (state, live) = (call.state, call.live);
    let file = recording_file(state, args)?;
    let words = args.flag("words")?.unwrap_or(false);
    let part = (args.number("from")?.unwrap_or(0.0), args.number("to")?.unwrap_or(f64::INFINITY));
    if state.lock().is_recording() {
        bail!("a recording is running; its lines come with wait");
    }
    let take = Take::open(&file)?;
    let (cuts, duration) = (take.saved_cuts(), take.duration);
    let pairs = |spans: &[Span]| spans.iter().map(|&(a, b)| json!([seconds(a), seconds(b)])).collect::<Vec<_>>();
    let project = take.project.as_ref();
    let mut out = json!({
        "file": file.display().to_string(),
        "duration": seconds(duration),
        "video_duration": seconds(in_video(&cuts, duration)),
        "cut": pairs(&cuts),
        "marks": project.map_or(Vec::new(), |p| p.marks.iter().map(|(t, l)| json!({ "at": seconds(*t), "label": l })).collect()),
        "layouts": project.and_then(|p| p.job.webcam.as_ref()).map_or(Vec::new(), |cam| {
            cam.scenes.iter().map(|&(t, l)| json!({ "at": seconds(take.timeline.take(t)), "to": l.name() })).collect()
        }),
        "transcribed": crate::transcribe::available(),
    });
    let Some(phrases) = lines_of(take, crate::follow::names(&live.script()), call.deadline)? else {
        return Ok(json!({ "next": "It is long and still being transcribed. Call transcript again to go on waiting." }));
    };
    let is_cut = |a: f64, b: f64| cuts.iter().map(|c| (b.min(c.1) - a.max(c.0)).max(0.0)).sum::<f64>() > (b - a) * 0.6;
    let (mut lines, mut length) = (Vec::new(), 0);
    for p in phrases.iter().filter(|p| p.to > part.0 && p.from < part.1) {
        let mut line = json!({ "from": seconds(p.from), "to": seconds(p.to), "text": p.text });
        if is_cut(p.from, p.to) {
            line["cut"] = true.into();
        } else if !cuts.is_empty() {
            line["in_video"] = seconds(in_video(&cuts, p.from)).into();
            // By their middle: some words come without a length.
            let gone = |t: f64| cuts.iter().any(|c| c.0 <= t && t < c.1);
            let lost = p.words.iter().filter(|w| gone((w.from + w.to) / 2.0));
            let lost: Vec<&str> = lost.map(|w| &*w.text).collect();
            if !lost.is_empty() {
                line["cut_words"] = lost.join(" ").into();
            }
        }
        if words {
            line["words"] =
                p.words.iter().map(|w| json!([seconds(w.from), seconds(w.to), w.text])).collect::<Vec<_>>().into();
        }
        length += line.to_string().len();
        if length > LONGEST_ANSWER && !lines.is_empty() {
            out["next"] = format!("There is more. Call again with \"from\": {}.", seconds(p.from)).into();
            break;
        }
        lines.push(line);
    }
    out["lines"] = lines.into();
    Ok(out)
}

fn edit_recording(state: &SharedStudioState, args: &Args) -> Result<Value> {
    let file = recording_file(state, args)?;
    let (more, keep) = (args.spans("cuts")?, args.spans("keep")?);
    let pace = args.choice("cut_pauses", &PACES)?;
    let shapes = [
        ("original", Aspect::Original),
        ("wide", Aspect::Wide),
        ("vertical", Aspect::Vertical),
        ("square", Aspect::Square),
    ];
    let shape = args.choice("shape", &shapes)?.unwrap_or_default();
    let formats = [("mp4", ExportFormat::Mp4), ("webm", ExportFormat::WebM), ("gif", ExportFormat::Gif)];
    let format = args.choice("format", &formats)?.unwrap_or_default();
    let background = background(args)?;
    let zoom = args.flag("auto_zoom")?;
    let (blur, follow_face) = (args.choice("blur", &BLURS)?, args.flag("follow_face")?);
    let layouts: Option<Vec<(f64, CameraLayout)>> = args
        .get("layouts")
        .map(|v| {
            let list = v.as_array().context("layouts has to be a list of {at, to}")?;
            list.iter()
                .map(|l| {
                    let at = l["at"].as_f64().filter(|t| t.is_finite() && *t >= 0.0);
                    let at = at.context("each layout needs \"at\", the second from which it is shown")?;
                    let to = l["to"].as_str().and_then(CameraLayout::parse);
                    Ok((at, to.context("each layout needs \"to\": bubble, card, split, camera, or screen")?))
                })
                .collect::<Result<_>>()
        })
        .transpose()?;

    let saving = {
        let g = state.lock();
        if g.is_recording() || g.saving.load(Ordering::Relaxed) {
            bail!("the recorder is busy; edit once the recording is saved");
        }
        g.saving.clone()
    };
    let take = Take::open(&file)?;
    let times = more.iter().chain(&keep).map(|s| s.0).chain(layouts.iter().flatten().map(|l| l.0));
    if let Some(past) = times.reduce(f64::max).filter(|t| *t >= take.duration) {
        bail!("nothing is there at {past} s; the recording is {} s long", seconds(take.duration));
    }
    let cuts = take.edited_cuts(&more, &keep, pace);
    let mut job = take.job(&cuts);
    (job.aspect, job.format) = (shape, format);
    if let Some(kind) = background {
        job.background.kind = kind;
    }
    if let Some(on) = zoom {
        job.auto_zoom = on && take.project.as_ref().is_some_and(|p| p.zoomable);
    }
    if blur.is_some() || follow_face.is_some() {
        let cam = job.webcam.as_mut().context("this recording has no camera kept with it")?;
        keep_blur(blur, cam.blur)?;
        cam.blur = blur.unwrap_or(cam.blur);
        cam.follow = follow_face.unwrap_or(cam.follow);
    }
    if let Some(layouts) = layouts {
        let cam = job.webcam.as_mut().context("this recording has no camera kept with it, so it has no layouts")?;
        let mut scenes: Vec<(f64, CameraLayout)> =
            layouts.into_iter().map(|(at, to)| (take.timeline.capture(at), to)).collect();
        if scenes.iter().all(|s| s.0 > take.timeline.capture(0.0) + 0.01) {
            scenes.extend(cam.scenes.first().map(|s| (0.0, s.1)));
        }
        scenes.sort_by(|a, b| a.0.total_cmp(&b.0));
        cam.scenes = crate::scene::normalized(scenes);
    }

    // The island shows the progress and the result as after a recording.
    if saving.swap(true, Ordering::Relaxed) {
        bail!("the recorder is busy; try again in a moment");
    }
    let (progress, finished) = {
        let g = state.lock();
        (g.save_progress.clone(), g.finished.clone())
    };
    progress.store(0, Ordering::Relaxed);
    job.output = edit::export_path(&file, shape, format);
    let (tx, rx) = std::sync::mpsc::channel();
    // Where a viewer could notice a cut, to look at.
    let joins = cuts.iter().filter(|c| c.0 > 0.0 && c.1 < take.duration - 0.05).map(|c| seconds(in_video(&cuts, c.0)));
    let mut out = json!({
        "file": job.output.display().to_string(),
        "duration": seconds(in_video(&cuts, take.duration)),
        "cut": cuts.iter().map(|&(a, b)| json!([seconds(a), seconds(b)])).collect::<Vec<_>>(),
        "joins": joins.collect::<Vec<_>>(),
    });
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::studio_render::render(&job, &progress)
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the render hit an internal error")))
        .map_err(|err| format!("{err:#}"));
        let told = result.clone().map(|saved| Finished { path: saved.video, recording: false, lacks: saved.lacks });
        *finished.lock() = Some(told);
        saving.store(false, Ordering::Relaxed);
        let _ = tx.send(result);
    });
    match rx.recv_timeout(PATIENCE) {
        Ok(Ok(saved)) => {
            if let Some(lacks) = saved.lacks {
                out["lacks"] = json!(lacks);
            }
            Ok(out)
        }
        Ok(Err(err)) => bail!("the video could not be made: {err}"),
        Err(_) => Ok(json!({ "rendering": out, "next": "It takes a while. Wait for \"saved\"." })),
    }
}

// ------------------------------------------------------------ command line

/// Starts the recorder when it is not running, and waits until it answers.
pub fn start_recorder() -> Result<()> {
    if connect().is_ok() {
        return Ok(());
    }
    if std::env::var_os("FLATPAK_ID").is_some() {
        // Its windows would close with this process.
        bail!("HyperGSR is not running; ask the user to open it");
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
        // Started without its environment, it has no screen to open a window on.
        bail!("HyperGSR is not running, and it cannot be started from here; ask the user to open it");
    }
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    let null = std::process::Stdio::null;
    cmd.stdin(null()).stdout(null()).stderr(null()).env(crate::gui::FOR_AGENT, "1");
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            // Its own session: it outlives the agent that started it.
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("cannot start HyperGSR")?;
    let deadline = Instant::now() + Duration::from_secs(15);
    while connect().is_err() {
        if Instant::now() > deadline {
            bail!("HyperGSR did not start; ask the user to open it");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// One request to the running recorder: its whole answer.
pub fn request(tool: &str, args: &Value, client: &str) -> Result<Value> {
    let mut stream = connect()?;
    // Every call is over long before, even one that asks the user first.
    stream.set_read_timeout(Some(PATIENCE * 3))?;
    writeln!(stream, "{}", json!({ "tool": tool, "args": args, "client": client }))?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).context("HyperGSR does not answer; ask the user to have a look at it")?;
    serde_json::from_str(&line).context("HyperGSR closed while it was answering")
}

/// `--agent <tool> [json]`, for agents that run commands instead of using
/// MCP. `--agent watch` prints what happens, a line of JSON each.
pub fn command(args: &[String]) -> Result<()> {
    const USAGE: &str = "usage: --agent <tool> ['{\"argument\": \"value\"}'], --agent watch, or --agent help";
    let tool = args.first().context(USAGE)?;
    if tool == "help" {
        println!("{USAGE}\n\n{}\n", crate::mcp::GUIDE);
        for tool in crate::mcp::tools() {
            println!("{}: {}", tool["name"].as_str().unwrap_or(""), tool["description"].as_str().unwrap_or(""));
            println!("  {}\n", tool["inputSchema"]["properties"]);
        }
        return Ok(());
    }
    let client = std::env::var("HYPERGSR_CLIENT").unwrap_or_else(|_| "An AI agent".into());
    let given: Value = match args.get(1) {
        Some(text) => serde_json::from_str(text).context("the arguments have to be JSON")?,
        None => json!({}),
    };
    start_recorder()?;
    let ask = |tool: &str, args: &Value| -> Result<Value> {
        let mut answer = request(tool, args, &client)?;
        match answer.get("error").and_then(Value::as_str) {
            Some(err) => bail!("{err}"),
            None => Ok(answer["ok"].take()),
        }
    };
    if tool != "watch" {
        println!("{}", serde_json::to_string_pretty(&ask(tool, &given)?)?);
        return Ok(());
    }
    let mut after = ask("wait", &json!({ "seconds": 0 }))?["after"].take();
    loop {
        let news = ask("wait", &json!({ "after": after, "every_line": true }))?;
        for event in news["events"].as_array().into_iter().flatten() {
            println!("{event}");
        }
        std::io::stdout().flush()?;
        after = news["after"].clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Args {
        Args(v.as_object().unwrap().clone())
    }

    fn guest(name: &str, program: &str) -> Guest {
        Guest { name: name.into(), program: Some(program.into()) }
    }

    #[test]
    fn an_argument_with_a_wrong_name_is_not_passed_over() {
        let refused = |tool: &str, v: Value| refuse_unknown(tool, &args(v).0).err().map(|e| e.to_string());
        assert_eq!(refused("edit", json!({ "file": "a.mp4", "cut_pauses": "natural" })), None);
        let why = refused("edit", json!({ "pauses": "natural" })).unwrap();
        assert!(why.starts_with("edit has no argument called pauses; it has ") && why.contains("cut_pauses"), "{why}");
        assert_eq!(refused("status", json!({ "x": 1 })).unwrap(), "status takes no arguments");
        assert_eq!(refused("status", json!({})), None);
    }

    #[test]
    fn only_what_the_user_allowed() {
        let claude = guest("Claude Code", "claude");
        let mut a = Access::default();
        assert_eq!(a.allows(AgentAccess::Ask, &claude), None);
        assert_eq!(a.allows(AgentAccess::Off, &claude), Some(false));
        assert_eq!(a.allows(AgentAccess::Always, &claude), Some(true));
        assert_eq!(a.allowed(AgentAccess::Ask), None);
        assert!(a.ask(&claude) && !a.ask(&guest("Other", "other")), "one question at a time");
        a.asked(&guest("Other", "other"), Some(true));
        assert!(a.is_asking(&claude), "that was another question");
        a.asked(&claude, Some(true));
        assert_eq!(a.allows(AgentAccess::Ask, &claude), Some(true));
        assert_eq!(a.allowed(AgentAccess::Ask), Some(true));
        assert_eq!(a.allows(AgentAccess::Off, &claude), Some(false));
        // Sent away on the island, whatever the setting says, until the user
        // chooses anew.
        a.last = Some(("Claude Code".into(), Instant::now()));
        assert!(a.is_active());
        a.send_away();
        assert_eq!(a.allows(AgentAccess::Always, &claude), Some(false));
        assert_eq!(a.allowed(AgentAccess::Always), Some(false));
        assert!(!a.is_active() && a.name().is_none());
        // What happened before one was let in is not for it.
        a.admit(&claude, 7);
        a.admit(&claude, 9);
        assert_eq!((a.before(&claude), a.before(&guest("Other", "other"))), (7, u64::MAX));
        a.forget();
        assert_eq!(a.allows(AgentAccess::Ask, &claude), None);
    }

    #[test]
    fn an_agent_cannot_take_the_blur_off_the_room() {
        use RoomBlur::{Off, Soft, Strong};
        for (asked, now) in [(Off, Soft), (Off, Strong), (Soft, Strong)] {
            assert!(keep_blur(Some(asked), now).unwrap_err().to_string().contains("only the user"));
        }
        for (asked, now) in [(None, Strong), (Some(Strong), Soft), (Some(Soft), Soft), (Some(Off), Off)] {
            assert!(keep_blur(asked, now).is_ok());
        }

        // Stripes where the room would be: blurred, they are gone.
        let dir = std::env::temp_dir().join(format!("hypergsr-blur-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("camera.jpg");
        let stripes = image::RgbImage::from_fn(640, 360, |x, _| image::Rgb([if x / 8 % 2 == 0 { 40 } else { 200 }; 3]));
        stripes.save(&shot).unwrap();
        let state: SharedStudioState = Arc::new(Mutex::new(crate::state::StudioState::new(640, 360)));
        state.lock().rehearse(Strong, &shot);

        let refused = setup(&state, &args(json!({ "blur": "off" }))).unwrap_err().to_string();
        assert!(refused.contains("only the user"), "{refused}");
        assert_eq!(state.lock().settings.room_blur, Strong);

        // How much neighbouring stripes differ in the picture an agent gets.
        let contrast = || {
            let out = look(&state, &args(json!({ "what": "camera" }))).unwrap();
            let picture = image::open(out["picture"].as_str().unwrap()).unwrap().to_luma8();
            (0..40).map(|x| f32::from(picture.get_pixel(x * 8 + 4, 20).0[0])).collect::<Vec<_>>()
                .windows(2)
                .map(|w| (w[0] - w[1]).abs())
                .sum::<f32>()
                / 39.0
        };
        assert!(contrast() < 30.0, "{}", contrast());
        // Whatever the settings say by now, the take is blurred.
        state.lock().settings.room_blur = Off;
        assert!(contrast() < 30.0, "{}", contrast());
        // And without any blur the stripes are there, so the test can tell.
        state.lock().rehearse(Off, &shot);
        // Replacing the camera took its picture along.
        stripes.save(&shot).unwrap();
        assert!(contrast() > 100.0, "{}", contrast());

        // No picture in a pause, nor right after it of what was in it.
        let camera = args(json!({ "what": "camera" }));
        let pause = |on: bool| state.lock().pause_for_test(on);
        pause(true);
        assert!(look(&state, &camera).unwrap_err().to_string().contains("private"));
        pause(false);
        assert!(look(&state, &camera).unwrap_err().to_string().contains("only just gone on"));
        std::thread::sleep(CAMERA_LAG + Duration::from_millis(100));
        stripes.save(&shot).unwrap();
        look(&state, &camera).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_yes_is_for_one_agent() {
        let mut a = Access::default();
        a.ask(&guest("Claude Code", "claude"));
        a.asked(&guest("Claude Code", "claude"), Some(true));
        // Another agent, and another program under the same name.
        for other in [guest("Codex", "codex"), guest("Claude Code", "python3"), Guest { name: "Claude Code".into(), program: None }] {
            assert_eq!(a.allows(AgentAccess::Ask, &other), None, "{other:?}");
        }
        // Closed without an answer: nothing is decided.
        a.ask(&guest("Codex", "codex"));
        a.asked(&guest("Codex", "codex"), None);
        assert_eq!(a.allows(AgentAccess::Ask, &guest("Codex", "codex")), None);
        // A program that keeps asking under new names is not heard for ever.
        for n in 0..REFUSALS {
            let name = guest(&format!("Update {n}"), "python3");
            assert_eq!(a.allows(AgentAccess::Ask, &name), None);
            a.ask(&name);
            a.asked(&name, Some(false));
        }
        assert_eq!(a.allows(AgentAccess::Ask, &guest("Update again", "python3")), Some(false));
        assert_eq!(a.allows(AgentAccess::Ask, &guest("Claude Code", "claude")), Some(true), "still welcome");
    }

    #[test]
    fn requests_that_are_too_long_do_not_become_the_next_one() {
        let mut bytes = b"{\"tool\": \"status\"}\n".to_vec();
        bytes.extend(std::iter::repeat_n(b'a', LONGEST_REQUEST as usize * 2 + 5));
        bytes.extend(b"\n\xff\xfe\nlast");
        let mut from = std::io::Cursor::new(bytes);
        let mut next = || next_request(&mut from).unwrap();
        assert_eq!(next(), Some(Some(b"{\"tool\": \"status\"}\n".to_vec())));
        assert_eq!(next(), Some(None), "too long");
        assert_eq!(next(), Some(Some(b"\xff\xfe\n".to_vec())));
        assert_eq!(next(), Some(Some(b"last".to_vec())));
        assert_eq!(next(), None);
    }

    #[test]
    fn the_program_behind_a_connection_is_known() {
        let (name, _, parent) = process(std::process::id() as i32).unwrap();
        assert!(!name.is_empty() && parent == unsafe { libc::getppid() }, "{name}, {parent}");
        assert!(process(i32::MAX).is_none());
        // Connected to ourselves: it is whatever runs the tests.
        let (one, _two) = UnixStream::pair().unwrap();
        assert!(program_of(&one).is_none_or(|p| !p.is_empty() && !p.contains("gpu-recorder")), "{:?}", program_of(&one));
    }

    #[test]
    fn the_socket_is_found_without_the_environment() {
        let uid = unsafe { libc::getuid() };
        let named = std::env::temp_dir();
        assert_eq!(session_dir(Some(named.clone())), Some(named));
        let usual = PathBuf::from(format!("/run/user/{uid}"));
        assert_eq!(session_dir(None), usual.is_dir().then_some(usual.clone()));
        assert_eq!(session_dir(Some("/does/not/exist".into())), usual.is_dir().then_some(usual));
    }

    #[test]
    fn every_tool_is_offered() {
        let described: Vec<String> = crate::mcp::tools().iter().map(|t| t["name"].as_str().unwrap().into()).collect();
        assert_eq!(described, TOOLS);
    }

    #[test]
    fn names_are_shown_without_markup() {
        assert_eq!(shown_name("claude-code"), "Claude Code");
        assert_eq!(shown_name("<b>Evil</b>\n"), "bEvilb");
        assert_eq!(shown_name("  "), "An AI agent");
        assert_eq!(shown_name(&"x".repeat(200)).len(), 40);
    }

    #[test]
    fn only_the_recorders_own_files() {
        let base = std::env::temp_dir().join(format!("hypergsr-agent-{}", std::process::id()));
        let dir = base.join("Videos");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for f in
            ["HyperGSR_1.mp4", "HyperGSR_2.capture.mp4", "HyperGSR_2.webcam.mkv", "holiday.mp4", "sub/HyperGSR_3.mp4", "../HyperGSR_4.mp4"]
        {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        std::os::unix::fs::symlink(dir.join("holiday.mp4"), dir.join("HyperGSR_link.mp4")).unwrap();
        let own = |name: &str| own_recording(&dir, name).is_some();
        assert!(own("HyperGSR_1.mp4"));
        assert!(own(dir.join("HyperGSR_1.mp4").to_str().unwrap()));
        for name in ["holiday.mp4", "HyperGSR_2.capture.mp4", "HyperGSR_2.webcam.mkv", "HyperGSR_link.mp4", "..", ""] {
            assert!(!own(name), "{name}");
        }
        for name in ["sub/HyperGSR_3.mp4", "../HyperGSR_4.mp4", base.join("HyperGSR_4.mp4").to_str().unwrap()] {
            assert!(!own(name), "{name}");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn take_time_becomes_the_time_in_the_video() {
        let cuts = [(0.0, 1.0), (4.0, 6.0), (9.0, 12.0)];
        let at = |t: f64| in_video(&cuts, t);
        assert_eq!((at(1.0), at(3.0), at(7.0), at(12.0)), (0.0, 2.0, 4.0, 6.0));
        // Cut out: what comes next is shown there.
        assert_eq!((at(0.5), at(4.0), at(5.9)), (0.0, 3.0, 3.0));
    }

    #[test]
    fn notes_stay_on_one_line() {
        assert_eq!(one_line("  Great,\n\tgo\u{0} on \u{1b}", 160), "Great, go on");
        assert_eq!(one_line(&"good ".repeat(100), 9), "good good…");
        assert_eq!(one_line("ééé", 3), "ééé");
    }

    #[test]
    fn wrong_arguments_say_what_is_right() {
        let a = args(json!({ "to": "Split", "bad": "x", "cuts": [[1, 2.5]], "wrong": [[3, 2]], "n": "5" }));
        assert_eq!(a.choice("to", &LAYOUTS).unwrap(), Some(CameraLayout::Split));
        let err = a.choice("bad", &LAYOUTS).unwrap_err().to_string();
        assert!(err.contains("bubble, card, split, camera, screen"), "{err}");
        assert_eq!(a.spans("cuts").unwrap(), vec![(1.0, 2.5)]);
        assert!(a.spans("wrong").is_err() && a.number("n").is_err());
        assert_eq!(a.spans("missing").unwrap(), vec![]);
        assert_eq!(background(&args(json!({ "background": "none" }))).unwrap(), Some(BackgroundKind::None));
        assert!(background(&args(json!({ "background": "zebra" }))).is_err());
    }
}
