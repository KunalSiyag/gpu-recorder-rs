//! Speech to text on this computer, through whisper.cpp's `whisper-server`
//! when it is installed. The sound never leaves the machine.

use crate::speech::{self, Span, RATE};
use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Word {
    pub from: f64,
    pub to: f64,
    pub text: String,
}

/// A line as it was said.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Phrase {
    pub from: f64,
    pub to: f64,
    /// Empty when there is no transcriber.
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<Word>,
}

/// Models that keep up with speech on a laptop's processor, best first: those
/// that know only English (`.en`) hear it best, and hear nothing else.
const MODELS: [&str; 6] =
    ["ggml-base.en.bin", "ggml-base.bin", "ggml-small.en.bin", "ggml-small.bin", "ggml-tiny.en.bin", "ggml-tiny.bin"];

/// Whether this desktop is in another language than English.
fn foreign() -> bool {
    let set = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().filter_map(|v| std::env::var(v).ok()).find(|v| !v.is_empty());
    set.is_some_and(|v| !["en", "C", "POSIX"].contains(&v.split(['_', '.', '@']).next().unwrap_or("")))
}

/// The file an environment variable names. Says so once if it is not there.
fn named(variable: &'static str) -> Option<PathBuf> {
    static TOLD: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    let path = PathBuf::from(std::env::var_os(variable).filter(|p| !p.is_empty())?);
    if path.is_file() {
        return Some(path);
    }
    let mut told = TOLD.lock();
    if !told.contains(&variable) {
        told.push(variable);
        eprintln!("[HyperGSR] {variable} is ignored: there is no file {}", path.display());
    }
    None
}

/// `sub` in every folder of `~/.local/share`: other apps keep whisper.cpp
/// and its models there too.
fn shared_dirs(sub: &str) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(crate::bundled::home_dir().join(".local/share"))
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.path().join(sub))
        .filter(|d| d.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// The server program and a model for it.
fn find() -> Option<(PathBuf, PathBuf)> {
    let model = named("HYPERGSR_WHISPER_MODEL");
    let server = named("HYPERGSR_WHISPER").or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .chain(shared_dirs("bin"))
            .map(|d| d.join("whisper-server"))
            .find(|p| p.is_file())
    })?;
    if let Some(model) = model {
        return Some((server, model));
    }
    let mut dirs = vec![crate::bundled::home_dir().join(".cache/whisper.cpp"), "/usr/share/whisper.cpp/models".into()];
    dirs.extend(server.parent().map(|d| d.join("../models")));
    dirs.extend(shared_dirs("models"));
    let mut models = MODELS;
    if foreign() {
        models.sort_by_key(|m| m.contains(".en."));
    }
    let model = models.iter().find_map(|m| dirs.iter().map(|d| d.join(m)).find(|p| p.is_file()))?;
    Some((server, model))
}

/// Whether speech can be transcribed here.
pub fn available() -> bool {
    find().is_some()
}

/// The language being spoken, for models that know several. Finding it takes
/// as long as all the rest, and goes wrong on short lines, so it is settled
/// after the first seconds of speech.
#[derive(Default)]
struct Language {
    /// Seconds of speech by the language they were taken for.
    heard: Vec<(String, f64)>,
}

impl Language {
    /// What to listen for next.
    fn name(&self) -> &str {
        let all: f64 = self.heard.iter().map(|h| h.1).sum();
        let most = self.heard.iter().max_by(|a, b| a.1.total_cmp(&b.1));
        most.filter(|m| m.1 >= 8.0 && m.1 >= all * 0.7).map_or("auto", |m| &m.0)
    }

    fn add(&mut self, language: &str, seconds: f64) {
        match self.heard.iter_mut().find(|h| h.0 == language) {
            Some(h) => h.1 += seconds,
            None => self.heard.push((language.to_string(), seconds)),
        }
    }
}

/// A running transcriber.
pub struct Whisper {
    child: Child,
    port: u16,
    language: Mutex<Language>,
}

impl Whisper {
    pub fn start() -> Result<Self> {
        let (server, model) = find().context("whisper-server (whisper.cpp) and a ggml model were not found")?;
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?.port();
        // Half the processor at most: a recording may be running.
        let threads = std::thread::available_parallelism().map_or(4, |n| (n.get() / 2).clamp(2, 8));
        let mut cmd = Command::new(server);
        cmd.arg("-m")
            .arg(model)
            .args(["--host", "127.0.0.1", "--port", &port.to_string(), "-t", &threads.to_string(), "-sns"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            use std::os::unix::process::CommandExt;
            // Ctrl+C in a terminal ends a recording, whose last line it still
            // has to write down.
            cmd.process_group(0).pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                libc::setpriority(libc::PRIO_PROCESS, 0, 5);
                Ok(())
            });
        }
        let child = cmd.spawn().context("cannot start whisper-server")?;
        let mut whisper = Self { child, port, language: Mutex::default() };
        let deadline = Instant::now() + Duration::from_secs(20);
        while whisper.connect().is_err() {
            if let Some(status) = whisper.child.try_wait()? {
                bail!("whisper-server stopped ({status})");
            }
            if Instant::now() > deadline {
                bail!("whisper-server did not start");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(whisper)
    }

    fn connect(&self) -> std::io::Result<TcpStream> {
        TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)), Duration::from_secs(2))
    }

    /// The words in `samples` (16 kHz mono), timed from its start. `hint` is
    /// text likely to be said, so names are spelled right.
    pub fn words(&self, samples: &[i16], hint: &str) -> Result<Vec<Word>> {
        // Whisper invents words for less than a second of sound.
        let mut padded = samples.to_vec();
        padded.resize(padded.len().max(RATE * 11 / 10), 0);
        let duration = samples.len() as f64 / RATE as f64;
        // Models for English alone take this for "en".
        let language = self.language.lock().name().to_string();
        let fields = [
            ("response_format", "verbose_json"),
            ("language", &language),
            ("prompt", hint),
            // Rating every language would take as long as all the rest.
            ("no_language_probabilities", "true"),
            ("audio_ctx", window(padded.len())),
        ];
        // A line that takes this long will not come.
        let patience = Duration::from_secs_f64(30.0 + 2.0 * duration);
        let reply = self.post(&wav(&padded), &fields, patience)?;
        let words = parse_words(&reply, duration);
        if let (false, Some(heard)) = (words.is_empty(), reply["language"].as_str()) {
            self.language.lock().add(heard, duration);
        }
        Ok(words)
    }

    /// Starts the server again after it crashed or hung.
    pub fn restart(&mut self) -> Result<()> {
        let _ = self.child.kill();
        let language = std::mem::take(&mut *self.language.lock());
        *self = Self::start()?;
        *self.language.lock() = language;
        Ok(())
    }

    fn post(&self, file: &[u8], fields: &[(&str, &str)], patience: Duration) -> Result<serde_json::Value> {
        const EDGE: &str = "hypergsr-form-edge-7c1f";
        let mut body = Vec::with_capacity(file.len() + 1024);
        for (name, value) in fields {
            write!(body, "--{EDGE}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")?;
        }
        write!(
            body,
            "--{EDGE}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )?;
        body.extend_from_slice(file);
        write!(body, "\r\n--{EDGE}--\r\n")?;
        let mut stream = self.connect()?;
        stream.set_read_timeout(Some(patience))?;
        write!(
            stream,
            "POST /inference HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
             Content-Type: multipart/form-data; boundary={EDGE}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )?;
        stream.write_all(&body)?;
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply)?;
        let start = reply.windows(4).position(|w| w == b"\r\n\r\n").context("no answer from whisper-server")? + 4;
        if !reply.starts_with(b"HTTP/1.1 200") {
            bail!("whisper-server: {}", String::from_utf8_lossy(&reply[start..]).trim());
        }
        Ok(serde_json::from_slice(&reply[start..])?)
    }
}

impl Drop for Whisper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How much the model looks at for `samples` of sound, in steps of 20 ms: 30
/// seconds unless told otherwise, however short the line, and it takes as
/// long. Half of that hears as well. With still less, the words are right but
/// their times are not.
fn window(samples: usize) -> &'static str {
    if samples <= RATE * 144 / 10 { "768" } else { "0" }
}

fn wav(samples: &[i16]) -> Vec<u8> {
    let bytes = samples.len() as u32 * 2;
    let rate = RATE as u32;
    let mut out = Vec::with_capacity(44 + bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    out.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    out
}

/// Words of a `verbose_json` reply, kept inside a `duration`-second sound
/// and in order. Segments that are more likely noise are left out.
fn parse_words(reply: &serde_json::Value, duration: f64) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    for segment in reply["segments"].as_array().into_iter().flatten() {
        let number = |v: &serde_json::Value| v.as_f64().unwrap_or(0.0);
        if number(&segment["no_speech_prob"]) > 0.6 && number(&segment["avg_logprob"]) < -0.8 {
            continue;
        }
        for w in segment["words"].as_array().into_iter().flatten() {
            let text = w["word"].as_str().unwrap_or("");
            let from = number(&w["start"]).clamp(words.last().map_or(0.0, |l| l.to), duration);
            let to = number(&w["end"]).clamp(from, duration);
            match words.last_mut() {
                // Pieces of a word, and punctuation, come without a space.
                Some(last) if !text.starts_with(' ') => {
                    last.text.push_str(text.trim_end());
                    last.to = to;
                }
                _ => words.push(Word { from, to, text: text.trim().to_string() }),
            }
        }
    }
    // Descriptions of sounds: [BLANK_AUDIO], (music), ♪.
    words.retain(|w| w.text.chars().any(char::is_alphanumeric) && !w.text.starts_with(['[', '(', '♪']));
    words
}

pub fn text_of(words: &[Word]) -> String {
    words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")
}

/// What is said in `file`, phrase by phrase, in file time. Each phrase is
/// transcribed alone, because times drift across pauses. Without a
/// transcriber the phrases have times but no text.
pub fn phrases(file: &Path, hint: &str) -> Result<Vec<Phrase>> {
    let samples = speech::samples(file)?;
    let levels: Vec<f32> = samples.chunks(speech::HOP).map(speech::rms_db).collect();
    let whisper = if available() { Some(Whisper::start()?) } else { None };
    let cut = |(from, to): Span| {
        // A little room, so the first and last sounds are whole.
        let a = ((from - 0.15).max(0.0) * RATE as f64) as usize;
        let b = (((to + 0.15) * RATE as f64) as usize).min(samples.len());
        (a as f64 / RATE as f64, &samples[a.min(b)..b])
    };
    let empty = |(from, to)| Phrase { from, to, text: String::new(), words: Vec::new() };
    let mut phrases: Vec<Phrase> = speech::phrases(&speech::segments(&levels)).into_iter().map(empty).collect();
    let Some(whisper) = whisper else { return Ok(phrases) };
    // The longest first: the language is plainest in them, and then known
    // for the short ones.
    let mut order: Vec<&mut Phrase> = phrases.iter_mut().collect();
    order.sort_by(|a, b| (b.to - b.from).total_cmp(&(a.to - a.from)));
    for p in order {
        let (shift, sound) = cut((p.from, p.to));
        p.words = whisper.words(sound, hint)?;
        for word in &mut p.words {
            word.from = (word.from + shift).clamp(p.from, p.to);
            word.to = (word.to + shift).clamp(p.from, p.to);
        }
        p.text = text_of(&p.words);
    }
    Ok(phrases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_a_window_holds_every_line_heard_live() {
        assert_eq!(window(RATE * 143 / 10), "768");
        assert_eq!(window(RATE * 25), "0");
    }

    #[test]
    fn words_are_joined_ordered_and_kept_in_range() {
        let reply = serde_json::json!({ "segments": [
            { "no_speech_prob": 0.01, "avg_logprob": -0.2, "words": [
                { "word": " side", "start": 0.0, "end": 0.4 },
                { "word": " proj", "start": 0.3, "end": 0.6 },
                { "word": "ects", "start": 0.6, "end": 0.8 },
                { "word": ".", "start": 0.8, "end": 9.0 },
            ]},
            { "no_speech_prob": 0.9, "avg_logprob": -1.4, "words": [{ "word": " Thanks", "start": 1.0, "end": 1.2 }]},
            { "no_speech_prob": 0.0, "avg_logprob": -0.2, "words": [{ "word": " [MUSIC]", "start": 1.0, "end": 1.2 }]},
        ]});
        let words = parse_words(&reply, 1.5);
        assert_eq!(text_of(&words), "side projects.");
        assert_eq!((words[1].from, words[1].to), (0.4, 1.5));
    }

    #[test]
    fn the_language_is_settled_by_the_first_seconds() {
        let mut l = Language::default();
        assert_eq!(l.name(), "auto");
        // A short line is easily taken for another language.
        l.add("english", 1.5);
        l.add("german", 4.0);
        assert_eq!(l.name(), "auto");
        l.add("german", 5.0);
        assert_eq!(l.name(), "german");
        // Two languages in one take: each line for itself.
        l.add("french", 9.0);
        assert_eq!(l.name(), "auto");
    }

    #[test]
    fn the_wav_header_states_its_size() {
        let w = wav(&[1, -1, 2]);
        assert_eq!(w.len(), 50);
        assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()), 6);
    }

    /// `HYPERGSR_SPEECH_TEST=<wav>` with whisper-server installed.
    #[test]
    #[ignore = "needs whisper-server and HYPERGSR_SPEECH_TEST"]
    fn transcribes_real_speech() {
        let file = PathBuf::from(std::env::var("HYPERGSR_SPEECH_TEST").unwrap());
        let started = Instant::now();
        let phrases = phrases(&file, "").unwrap();
        for p in &phrases {
            println!("{:6.2} {:6.2}  {}", p.from, p.to, p.text);
        }
        println!("{:.1?}", started.elapsed());
        let text = phrases.iter().map(|p| p.text.to_lowercase()).collect::<Vec<_>>().join(" ");
        for word in ["builder", "notebook", "plan", "wait"] {
            assert!(text.contains(word), "{word}: {text}");
        }
    }
}
