//! FFmpeg capability probing and the argument sets shared by the live capture
//! and the studio render pass.

use crate::settings::{AudioMode, Quality, Region};
use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoEncoder {
    Nvenc,
    Vaapi { device: PathBuf },
    X264,
}

impl VideoEncoder {
    /// Options before an input that let the same graphics card decode it.
    /// FFmpeg does it itself if the card cannot.
    pub fn decode_args(&self) -> Vec<String> {
        match self {
            VideoEncoder::Nvenc => ["-hwaccel", "cuda"].map(String::from).to_vec(),
            VideoEncoder::Vaapi { device } => {
                ["-hwaccel", "vaapi", "-hwaccel_device", &device.display().to_string()].map(String::from).to_vec()
            }
            VideoEncoder::X264 => Vec::new(),
        }
    }
}

impl VideoEncoder {
    pub fn label(&self) -> &'static str {
        match self {
            VideoEncoder::Nvenc => "NVENC",
            VideoEncoder::Vaapi { .. } => "VAAPI",
            VideoEncoder::X264 => "x264",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Capabilities {
    pub ffmpeg: bool,
    pub encoder: VideoEncoder,
    pub pulse: bool,
    /// `-fps_mode` exists since FFmpeg 5.1; older releases only know `-vsync`.
    pub fps_mode: bool,
    /// Whether finished packets can wait for a slow disk (FFmpeg 6 and later).
    pub write_queue: bool,
}

/// An FFmpeg to start. Ctrl+C in a terminal goes to every program of the
/// recorder's group, but it is meant for the recorder alone, which still needs
/// these to save what it has. So each gets a group of its own. They end when
/// nobody is there any more to read from or to write to them.
pub fn command() -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-hide_banner").stdin(Stdio::null()).process_group(0);
    cmd
}

impl Capabilities {
    /// Arguments that keep frame timestamps as they are.
    pub fn passthrough_timing(&self) -> [&'static str; 2] {
        if self.fps_mode {
            ["-fps_mode", "passthrough"]
        } else {
            ["-vsync", "passthrough"]
        }
    }
}

static CAPABILITIES: Mutex<Option<&'static Capabilities>> = Mutex::new(None);

/// Probes FFmpeg once per process. Call `warm_up` at startup so the first
/// recording does not wait for the probe.
pub fn capabilities() -> &'static Capabilities {
    CAPABILITIES.lock().get_or_insert_with(|| Box::leak(Box::new(probe_capabilities())))
}

/// Looks again at what works, for the next recording: an encoder can stop
/// working, as NVENC often does after the computer slept.
pub fn probe_again() {
    std::thread::spawn(|| {
        let found: &'static Capabilities = Box::leak(Box::new(probe_capabilities()));
        *CAPABILITIES.lock() = Some(found);
    });
}

pub fn warm_up() {
    std::thread::spawn(|| {
        capabilities();
        crate::encoder::ActiveEncoderSession::warm_up();
        crate::encoder::portal_cursor_metadata();
        // Read before the state exists, to ask the camera early.
        let settings = crate::settings::RecorderSettings::load();
        if settings.webcam != crate::settings::Webcam::Off {
            crate::webcam::warm_up(settings.webcam_name.as_deref());
        }
    });
}

fn ffmpeg_ok(args: &[&str]) -> bool {
    command()
        .args(["-loglevel", "error"])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn probe_capabilities() -> Capabilities {
    let devices = command()
        .arg("-devices")
        .stderr(Stdio::null())
        .output();
    let Ok(devices) = devices else {
        return Capabilities {
            ffmpeg: false,
            encoder: VideoEncoder::X264,
            pulse: false,
            fps_mode: true,
            write_queue: false,
        };
    };
    let pulse = String::from_utf8_lossy(&devices.stdout)
        .lines()
        .any(|l| l.split_whitespace().nth(1) == Some("pulse") && l.trim_start().starts_with('D'));

    let test_src = ["-f", "lavfi", "-i", "color=c=black:s=256x256:r=1", "-frames:v", "1"];
    let encoder = if std::env::var("HYPERGSR_ENCODER").as_deref() == Ok("x264") {
        VideoEncoder::X264
    } else if ffmpeg_ok(&[&test_src[..], &["-vf", "format=bgr0", "-c:v", "h264_nvenc", "-f", "null", "-"]].concat()) {
        VideoEncoder::Nvenc
    } else {
        render_nodes()
            .into_iter()
            .find(|node| {
                let node = node.to_string_lossy();
                ffmpeg_ok(
                    &[
                        &["-vaapi_device", node.as_ref()][..],
                        &test_src[..],
                        &["-vf", "format=nv12,hwupload", "-c:v", "h264_vaapi", "-f", "null", "-"],
                    ]
                    .concat(),
                )
            })
            .map(|device| VideoEncoder::Vaapi { device })
            .unwrap_or(VideoEncoder::X264)
    };
    let accepts = |option: &str, value: &str| ffmpeg_ok(&[&test_src[..], &[option, value, "-f", "null", "-"]].concat());
    let fps_mode = accepts("-fps_mode", "passthrough");
    let write_queue = accepts("-thread_queue_size", "1024");
    Capabilities {
        ffmpeg: true,
        encoder,
        pulse,
        fps_mode,
        write_queue,
    }
}

/// Whether FFmpeg can write WebM, which not every build of it can.
pub fn writes_webm() -> bool {
    static KNOWN: OnceLock<bool> = OnceLock::new();
    *KNOWN.get_or_init(|| {
        let encoders = command()
            .arg("-encoders")
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        encoders.contains("libvpx-vp9") && encoders.contains("libopus")
    })
}

fn render_nodes() -> Vec<PathBuf> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .map(|dir| {
            dir.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("renderD"))
                })
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    nodes
}

/// Describes what every encoder here produces: sRGB screen content in
/// limited-range BT.601 YCbCr. Without tags, players guess BT.709 for HD
/// video and shift the colors.
pub const COLOR_TAGS: &[&str] = &[
    "-colorspace",
    "smpte170m",
    "-color_primaries",
    "bt709",
    "-color_trc",
    "bt709",
    "-color_range",
    "tv",
];

fn push(args: &mut Vec<String>, items: &[&str]) {
    args.extend(items.iter().map(|s| s.to_string()));
}

/// Video encoder arguments. `filters` are applied before any upload; NVENC
/// converts RGB to YUV on the GPU, so it needs no conversion filter.
pub fn video_encoder_args(encoder: &VideoEncoder, quality: Quality, filters: &[String]) -> Vec<String> {
    encoder_args(encoder, quality, filters, "p5")
}

fn encoder_args(encoder: &VideoEncoder, quality: Quality, filters: &[String], nvenc_preset: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut chain: Vec<String> = filters.to_vec();
    match encoder {
        VideoEncoder::Nvenc => {
            if !chain.is_empty() {
                args.push("-vf".into());
                args.push(chain.join(","));
            }
            let cq = match quality {
                Quality::Standard => "24",
                Quality::High => "19",
            };
            push(
                &mut args,
                &["-c:v", "h264_nvenc", "-preset", nvenc_preset, "-tune", "hq", "-rc", "vbr", "-cq", cq, "-b:v", "0"],
            );
            push(&mut args, &["-spatial-aq", "1", "-profile:v", "high"]);
        }
        VideoEncoder::Vaapi { device } => {
            args.push("-vaapi_device".into());
            args.push(device.display().to_string());
            chain.push("format=nv12".into());
            chain.push("hwupload".into());
            args.push("-vf".into());
            args.push(chain.join(","));
            let qp = match quality {
                Quality::Standard => "25",
                Quality::High => "20",
            };
            push(&mut args, &["-c:v", "h264_vaapi", "-qp", qp]);
        }
        VideoEncoder::X264 => {
            if !chain.is_empty() {
                args.push("-vf".into());
                args.push(chain.join(","));
            }
            let crf = match quality {
                Quality::Standard => "23",
                Quality::High => "18",
            };
            push(
                &mut args,
                &["-c:v", "libx264", "-preset", "veryfast", "-crf", crf, "-pix_fmt", "yuv420p"],
            );
        }
    }
    args
}

/// Cuts a capture that ended badly (a full disk, a crash) after its last whole
/// fragment, and to nothing without one. FFmpeg opens a file that ends within a
/// fragment's data, but none that ends within a fragment's header, however much
/// was recorded before it.
pub fn drop_torn_end(path: &Path) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::options().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let (mut at, mut whole) = (0u64, 0u64);
    let mut head = [0u8; 16];
    while at + 16 <= len {
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut head)?;
        let long = u64::from_be_bytes(head[8..].try_into().expect("8 bytes"));
        let size = match u32::from_be_bytes(head[..4].try_into().expect("4 bytes")) {
            1 => long,
            size => size.into(),
        };
        // Not a capture after all; leave it alone.
        if size < 8 || (at == 0 && &head[4..8] != b"ftyp") {
            return Ok(());
        }
        at = at.saturating_add(size);
        if &head[4..8] == b"mdat" && at <= len {
            whole = at;
        }
    }
    if whole < len && at != len {
        file.set_len(whole)?;
    }
    Ok(())
}

/// Cleans up a microphone: drops rumble below 80 Hz and removes steady
/// background noise (fans, hum, hiss), tracking it as it changes. The noise
/// filter hands sound on 25 ms late without telling, which the end corrects.
pub const MIC_CLEANUP: &str = "highpass=f=80,afftdn=nr=12:nf=-50:tn=1,asetpts=PTS-0.025/TB";

/// Starts a sound together with the video and keeps it in time: what comes
/// earlier is dropped, silence fills gaps, and stretching it a little makes up
/// for a sound card whose clock is not quite right. Time counts from the start
/// of the video, which the capture helper puts in for `RTCSTART/1000000`.
/// `flags=res` matters: resampling that begins later loses its place.
const IN_TIME: &str = "asetpts=PTS-RTCSTART/1000000/TB,aresample=async=1000:flags=res:first_pts=0";
/// Back to the wall clock, which stamps the video.
const WALL_CLOCK: &str = "asetpts=PTS+RTCSTART/1000000/TB";

/// A microphone: what the sound server calls it, and what people do.
#[derive(Debug, Clone, PartialEq)]
pub struct Mic {
    pub id: String,
    pub name: String,
    /// The one the desktop is set to.
    pub default: bool,
}

/// The microphones that are plugged in. Asking takes up to a tenth of a second.
pub fn mics() -> Vec<Mic> {
    let listed = command().args(["-sources", "pulse"]).output();
    listed.map(|out| parse_mics(&String::from_utf8_lossy(&out.stdout))).unwrap_or_default()
}

/// Reads lines such as `* alsa_input.usb-yeti [Blue Yeti] (none)`, where the
/// star marks the default.
fn parse_mics(listed: &str) -> Vec<Mic> {
    let mic = |line: &str| {
        let (id, rest) = line.get(2..)?.split_once(" [")?;
        let name = rest.rsplit_once(']')?.0;
        // What a loudspeaker plays can be recorded like a microphone.
        let speaker = id.ends_with(".monitor");
        (!speaker).then(|| Mic { id: id.to_string(), name: name.to_string(), default: line.starts_with('*') })
    };
    listed.lines().filter_map(mic).collect()
}

/// The one that is recorded: the chosen one while it is plugged in, otherwise
/// the one the desktop is set to.
pub fn mic_in_use<'a>(mics: &'a [Mic], chosen: Option<&str>) -> Option<&'a Mic> {
    mics.iter().find(|m| Some(m.id.as_str()) == chosen).or_else(|| mics.iter().find(|m| m.default))
}

static CHOSEN_MIC: Mutex<Option<String>> = Mutex::new(None);

/// Everyone who opens the microphone from now on gets this one; with `None`,
/// the one the desktop is set to.
pub fn choose_mic(id: Option<&str>) {
    *CHOSEN_MIC.lock() = id.map(str::to_string);
}

/// The chosen microphone, if it is plugged in.
fn chosen_mic() -> Option<String> {
    static SEEN: Mutex<Option<(Instant, Vec<Mic>)>> = Mutex::new(None);
    let chosen = CHOSEN_MIC.lock().clone()?;
    let mut seen = SEEN.lock();
    // A recording and those who listen along ask one after the other.
    if seen.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(2)) {
        *seen = Some((Instant::now(), mics()));
    }
    seen.as_ref().is_some_and(|(_, mics)| mics.iter().any(|m| m.id == chosen)).then_some(chosen)
}

/// Input arguments that open the microphone. `HYPERGSR_MIC` names another
/// PulseAudio source, or, for testing, a sound file: it plays as if it began
/// when it was last written, so everyone who listens hears the same.
pub fn mic_input() -> Vec<String> {
    let source = std::env::var("HYPERGSR_MIC").ok().or_else(chosen_mic);
    let source = source.unwrap_or_else(|| "@DEFAULT_SOURCE@".to_string());
    let began = std::fs::metadata(&source).ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok());
    let mut args: Vec<String> = match began {
        Some(began) => {
            let at = began.elapsed().unwrap_or_default().as_secs_f64();
            // Stamped with the wall clock, as Pulse stamps a microphone.
            let clock = began.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64();
            ["-re", "-ss", &format!("{at:.3}"), "-itsoffset", &format!("{clock:.3}")].map(String::from).to_vec()
        }
        // Small pieces, so listeners hear it without delay.
        None => ["-f", "pulse", "-fragment_size", "3200"].map(String::from).to_vec(),
    };
    args.extend(["-i".to_string(), source]);
    args
}

/// Where a capture is written.
pub enum CaptureTarget<'a> {
    /// One fragmented MP4.
    File(&'a Path),
    /// A ring of `count` MPEG-TS segments of about `segment_sec` each in
    /// `dir`, the oldest overwritten first, timestamps continuous.
    Ring { dir: &'a Path, segment_sec: u32, count: u32 },
}

/// Output arguments for the capture helper: audio inputs, encoder, and a
/// fragmented MP4 that stays playable up to the last keyframe if the recorder
/// is killed. The helper supplies the video input itself.
pub fn capture_output_args(
    encoder: &VideoEncoder,
    quality: Quality,
    fps: u32,
    audio: AudioMode,
    clean_mic: bool,
    region: Option<Region>,
    target: &CaptureTarget,
) -> Vec<String> {
    let mut args = Vec::new();
    let mut audio_inputs = 0;
    if audio.records_system() {
        // FFmpeg reads no video while the sound is behind, so system sound also
        // has to come in small pieces, or frames pile up and get dropped.
        push(&mut args, &["-thread_queue_size", "1024", "-f", "pulse", "-fragment_size", "3200", "-i", "@DEFAULT_MONITOR@"]);
        audio_inputs += 1;
    }
    if audio.records_microphone() {
        push(&mut args, &["-thread_queue_size", "1024"]);
        args.extend(mic_input());
        audio_inputs += 1;
    }

    push(&mut args, &["-map", "0:v:0"]);
    let mic_filter = if clean_mic { MIC_CLEANUP } else { "anull" };
    match (audio_inputs, audio.records_microphone()) {
        (0, _) => {}
        (1, with_mic) => {
            let first = if with_mic { mic_filter } else { "anull" };
            push(&mut args, &["-map", "1:a:0", "-af", &format!("{first},{IN_TIME},{WALL_CLOCK}")]);
        }
        _ => {
            // amix looks at no time stamps: it lines up what comes first.
            let graph = format!(
                "[1:a]{IN_TIME}[system];[2:a]{mic_filter},{IN_TIME}[mic];\
                 [system][mic]amix=inputs=2:duration=longest:normalize=0,{WALL_CLOCK}[mix]"
            );
            push(&mut args, &["-filter_complex", &graph, "-map", "[mix]"]);
        }
    }

    // 4:2:0 encoders need even sizes; a window can be any size. The fps
    // filter turns the wall-clock-stamped frames into a constant rate,
    // starting from the first frame's real time rather than zero.
    let filters = vec![
        region.map_or_else(|| "crop=trunc(iw/2)*2:trunc(ih/2)*2".to_string(), |r| r.crop_filter()),
        format!("fps={fps}"),
    ];
    // An encoder that is a little too slow never catches up, because the frames it
    // misses are filled with repeats it has to encode as well. p5 does 53 frames
    // a second in 4K on a mobile RTX 3050 and p4 82, at the same size and quality.
    args.extend(encoder_args(encoder, quality, &filters, "p4"));
    push(&mut args, COLOR_TAGS);
    let gop = (fps * 2).to_string();
    push(&mut args, &capabilities().passthrough_timing());
    push(&mut args, &["-g", &gop]);
    // By default 8 packets can wait for the disk. When it is busy for longer,
    // frames get lost; this is enough for ten seconds.
    if capabilities().write_queue {
        push(&mut args, &["-thread_queue_size", "1024"]);
    }
    if audio_inputs > 0 {
        push(&mut args, &["-c:a", "aac", "-b:a", "192k", "-shortest"]);
    }
    // Video and Pulse audio are both stamped with the wall clock; keeping
    // those stamps and shifting the file once keeps them in sync, where
    // FFmpeg would otherwise start each input at zero on its own.
    push(&mut args, &["-copyts", "-avoid_negative_ts", "make_zero"]);
    match target {
        CaptureTarget::File(output) => {
            // delay_moov keeps each track's real start, so audio that began
            // before the first frame stays in sync instead of being pulled to zero.
            // Unflushed, the end of each fragment waits in FFmpeg for the next one.
            push(
                &mut args,
                &["-movflags", "+frag_keyframe+empty_moov+default_base_moof+delay_moov", "-flush_packets", "1", "-f", "mp4"],
            );
            args.push(output.display().to_string());
        }
        CaptureTarget::Ring { dir, segment_sec, count } => {
            push(&mut args, &["-f", "segment", "-segment_format", "mpegts", "-reset_timestamps", "0"]);
            push(&mut args, &["-segment_time", &segment_sec.to_string(), "-segment_wrap", &count.to_string()]);
            args.push(dir.join("seg%03d.ts").display().to_string());
        }
    }
    args
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoInfo {
    /// Size of the picture as players show it: turned the way the file says,
    /// with square pixels, and even.
    pub width: usize,
    pub height: usize,
    /// Size of the pictures that FFmpeg hands over, which it turns by itself.
    pub decoded: (usize, usize),
    pub duration_sec: f64,
    pub has_audio: bool,
    /// Time of the first video frame; audio may start before it.
    pub video_start_sec: f64,
    /// Frame rate of the video stream, when stated.
    pub fps: Option<f64>,
    /// The sound can go into an MP4 as it is.
    pub mp4_audio: bool,
    /// It is several captures in one, see [`concat_segments`].
    pub joined: bool,
    pub colors: Colors,
}

/// How a video stores its colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colors {
    /// The way everything recorded here does, see [`COLOR_TAGS`].
    Ours,
    /// As BT.709 in 8 bits, 4:2:0, and limited range, whether it says so or
    /// not: the usual file from a phone, OBS, or the web.
    Hd,
    /// Another way, which the file states.
    Stated,
    /// The file does not say; players take HD video for BT.709.
    Unstated,
}

impl VideoInfo {
    /// A filter that brings the decoded pictures to the size that is shown.
    /// It leaves those alone that have it, but a video can change its size on
    /// the way, as browsers record a window that somebody resizes.
    pub fn to_shown(&self) -> String {
        let (shown, decoded) = ((self.width, self.height), self.decoded);
        if decoded != shown && (decoded.0 & !1, decoded.1 & !1) == shown {
            format!("scale={}:{},crop={}:{}:0:0", decoded.0, decoded.1, shown.0, shown.1)
        } else {
            format!("scale={}:{}", shown.0, shown.1)
        }
    }
}

/// Reads size, duration, and when the picture starts from what FFmpeg says
/// about the file. It is always installed, unlike ffprobe (the Flatpak ships
/// without it).
pub fn probe_video(path: &Path) -> Result<VideoInfo> {
    /// What the files that were looked at last are, when they had this size
    /// and time: saving a recording and opening it ask several times.
    type Known = ((PathBuf, u64, SystemTime), Arc<Mutex<Option<VideoInfo>>>);
    static KNOWN: Mutex<Vec<Known>> = Mutex::new(Vec::new());
    let Ok((size, changed)) = std::fs::metadata(path).and_then(|m| Ok((m.len(), m.modified()?))) else {
        return look_at(path);
    };
    let key = (path.to_path_buf(), size, changed);
    let mut known = KNOWN.lock();
    let info = known.iter().find(|k| k.0 == key).map(|k| k.1.clone()).unwrap_or_else(|| {
        known.insert(0, (key, Arc::default()));
        known.truncate(8);
        known[0].1.clone()
    });
    drop(known);
    // Whoever asks while another one looks waits for what that one sees.
    let mut info = info.lock();
    if info.is_none() {
        *info = Some(look_at(path)?);
    }
    info.context("cannot read the video")
}

fn look_at(path: &Path) -> Result<VideoInfo> {
    let out = command()
        // More threads would only decode pictures that nobody asked for.
        .args(["-threads", "1", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-frames:v", "1", "-vf", "showinfo", "-threads", "1", "-f", "null", "-"])
        .stdout(Stdio::null())
        .output()
        .context("cannot run ffmpeg")?;
    let text = String::from_utf8_lossy(&out.stderr);
    let mut info = parse_probe(&text).with_context(|| format!("cannot read video info from {}", path.display()))?;
    info.video_start_sec = first_pts(&text).unwrap_or(0.0);
    Ok(info)
}

/// Timestamp of the first decoded video frame, from FFmpeg's showinfo.
fn first_pts(log: &str) -> Option<f64> {
    let rest = &log[log.find("pts_time:")? + "pts_time:".len()..];
    let value: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect();
    value.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0 && *v < 5.0)
}

/// Size of the first decoded frame, and how wide its pixels are for their
/// height, from FFmpeg's showinfo.
fn first_shape(log: &str) -> Option<((usize, usize), f64)> {
    let frame = &log[log.find(" pts_time:")?..];
    let value = |name: &str| frame.split_once(name)?.1.split_whitespace().next();
    let (w, h) = value(" s:")?.split_once('x')?;
    let (across, down) = value(" sar:")?.split_once('/')?;
    let wide = across.parse::<f64>().ok()? / down.parse::<f64>().ok()?;
    Some(((w.parse().ok()?, h.parse().ok()?), wide))
}

/// The size that players show pictures of size `(w, h)` in, if their pixels
/// are `wide` times as wide as high. Nobody sees a difference of a hundredth,
/// but scaling would cost sharpness.
fn shown_size((w, h): (usize, usize), wide: f64) -> (usize, usize) {
    let stretched = |v: usize, by: f64| ((v as f64 * by / 2.0).round() as usize * 2).max(2);
    match wide {
        1.01..8.0 => (stretched(w, wide), h & !1),
        0.125..0.99 => (w & !1, stretched(h, 1.0 / wide)),
        _ => (w & !1, h & !1),
    }
}

fn parse_probe(text: &str) -> Result<VideoInfo> {
    let mut duration_sec = 0.0;
    let mut size = None;
    let mut has_audio = false;
    let mut mp4_audio = false;
    let mut fps = None;
    let mut joined = false;
    // What follows is about the output of this command.
    for line in text.lines().take_while(|l| !l.starts_with("Output #")) {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Duration: ") {
            let stamp = rest.split(',').next().unwrap_or("");
            let parts: Vec<f64> = stamp.split(':').filter_map(|p| p.trim().parse().ok()).collect();
            if parts.len() == 3 {
                duration_sec = parts[0] * 3600.0 + parts[1] * 60.0 + parts[2];
            }
            // Matroska says when the file ends. That is not how long it is:
            // the camera's files begin at the time on the computer's clock.
            let start = rest.split_once("start: ").and_then(|(_, s)| s.split(',').next()?.trim().parse::<f64>().ok());
            if let Some(start) = start.filter(|_| text.contains("Input #0, matroska")) {
                duration_sec = (duration_sec - start).max(0.0);
            }
        } else if line.starts_with("Stream #") && line.contains(": Video: ") && size.is_none() {
            size = line
                .split([',', ' '])
                .filter_map(|tok| {
                    let (w, h) = tok.split_once('x')?;
                    Some((w.parse::<usize>().ok()?, h.parse::<usize>().ok()?))
                })
                .find(|&(w, h)| w > 0 && h > 0);
            fps = line
                .split(',')
                .find_map(|tok| tok.trim().strip_suffix(" fps")?.parse::<f64>().ok())
                .filter(|f| f.is_finite() && *f > 0.0);
        } else if let Some((_, audio)) = line.split_once(": Audio: ").filter(|_| line.starts_with("Stream #")) {
            if !has_audio {
                mp4_audio = audio.starts_with("aac") || audio.starts_with("mp3");
            }
            has_audio = true;
        } else if line.starts_with("comment") && line.ends_with(JOINED) {
            joined = true;
        }
    }
    let Some(stored) = size else {
        bail!("no video stream");
    };
    let (decoded, wide) = first_shape(text).unwrap_or((stored, 1.0));
    let (width, height) = shown_size(decoded, wide);
    Ok(VideoInfo {
        width,
        height,
        decoded,
        duration_sec,
        has_audio,
        video_start_sec: 0.0,
        fps,
        mp4_audio,
        joined,
        colors: parse_colors(text, stored),
    })
}

/// Reads the colours of the first frame, stored in `size`, from FFmpeg's showinfo.
fn parse_colors(log: &str, size: (usize, usize)) -> Colors {
    let value = |name: &str| log.split_once(name).map_or("", |(_, v)| v.split_whitespace().next().unwrap_or(""));
    let limited = !matches!(value("color_range:"), "pc" | "jpeg") && !value("fmt:").starts_with("yuvj");
    match value("color_space:") {
        "smpte170m" | "bt470bg" if limited => Colors::Ours,
        // Small video is BT.601 unless it says otherwise.
        "unknown" | "" if limited && size.0 < 1280 && size.1 <= 576 => Colors::Ours,
        "bt709" | "unknown" | "" if limited && value("fmt:") == "yuv420p" => Colors::Hd,
        "unknown" | "" => Colors::Unstated,
        _ => Colors::Stated,
    }
}

/// Before an input: its filters stay when the picture changes its size, its
/// format, or only what it says about its colours. FFmpeg would build them
/// anew, and `fps` would count from the start again. `scale` copes with it.
pub const KEEP_FILTERS: [&str; 2] = ["-reinit_filter:v", "0"];

/// Makes a pipe to or from FFmpeg hold more than its usual 64 KiB, so neither
/// side waits for the other several times per picture. Returns what it holds.
pub fn widen_pipe(pipe: &impl std::os::fd::AsRawFd) -> usize {
    let fd = pipe.as_raw_fd();
    // SAFETY: plain calls on an open pipe; where 1 MiB is not allowed the
    // size stays as it was.
    let size = unsafe {
        libc::fcntl(fd, libc::F_SETPIPE_SZ, 1 << 20);
        libc::fcntl(fd, libc::F_GETPIPE_SZ)
    };
    usize::try_from(size).unwrap_or(1 << 20)
}

/// A capture file to join, and the file time it is worth keeping up to.
pub struct Segment {
    pub path: PathBuf,
    pub end_sec: Option<f64>,
}

fn concat_list(segments: &[Segment]) -> String {
    let mut list = String::from("ffconcat version 1.0\n");
    for seg in segments {
        let path = seg.path.display().to_string().replace('\'', "'\\''");
        list.push_str(&format!("file '{path}'\n"));
        if let Some(end) = seg.end_sec {
            list.push_str(&format!("outpoint {end:.6}\n"));
        }
    }
    list
}

/// Marks a file of [`concat_segments`].
const JOINED: &str = "joined captures";

/// Joins captures of the same size, made with the same settings, into one MP4
/// without re-encoding. Each segment starts where the previous one's kept part
/// ends. The file is marked, because a graphics card may fail to decode the
/// next one of them; FFmpeg goes on without it, but counts the frames anew.
pub fn concat_segments(segments: &[Segment], output: &Path) -> Result<()> {
    let list_path = output.with_extension("concat.txt");
    std::fs::write(&list_path, concat_list(segments)).context("cannot write the segment list")?;
    let status = command()
        .args(["-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list_path)
        .args(["-map", "0", "-c", "copy", "-metadata", &format!("comment={JOINED}"), "-f", "mp4"])
        .arg(output)
        .stdout(Stdio::null())
        .status()
        .context("cannot run ffmpeg");
    let _ = std::fs::remove_file(&list_path);
    if !status?.success() {
        bail!("ffmpeg could not join the recording's parts");
    }
    Ok(())
}

/// Where the picture of a video goes in a frame of another size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    pub frame: (usize, usize),
    /// The size the picture gets, and where its top left corner is.
    pub size: (usize, usize),
    pub corner: (usize, usize),
}

impl Fit {
    /// Shows all of a `picture`, as large as possible. One that is nearly as
    /// large as the frame keeps its size, which leaves it sharp.
    pub fn new(picture: (usize, usize), frame: (usize, usize)) -> Self {
        let scale = (frame.0 as f64 / picture.0 as f64).min(frame.1 as f64 / picture.1 as f64);
        let scale = if (1.0..1.1).contains(&scale) { 1.0 } else { scale };
        let even = |v: usize, most: usize| ((v as f64 * scale / 2.0).round() as usize * 2).clamp(2, most);
        let size = (even(picture.0, frame.0), even(picture.1, frame.1));
        Self { frame, size, corner: ((frame.0 - size.0) / 4 * 2, (frame.1 - size.1) / 4 * 2) }
    }

    /// Where a point of the picture is in the frame, both from 0 to 1.
    pub fn point(&self, (x, y): (f32, f32)) -> (f32, f32) {
        let to = |v: f32, size: usize, corner: usize, frame: usize| (corner as f32 + v * size as f32) / frame as f32;
        (to(x, self.size.0, self.corner.0, self.frame.0), to(y, self.size.1, self.corner.1, self.frame.1))
    }
}

/// Writes the capture `input` again with a frame of another size, black around
/// the picture. Its sound and all times stay the same.
pub fn refit(input: &Path, output: &Path, fit: &Fit) -> Result<()> {
    let Fit { frame, size, corner } = *fit;
    let filter = format!("scale={}:{},pad={}:{}:{}:{}", size.0, size.1, frame.0, frame.1, corner.0, corner.1);
    let write = |encoder: &VideoEncoder| {
        command()
            .args(["-loglevel", "error", "-y", "-i"])
            .arg(input)
            .args(["-map", "0:v:0", "-map", "0:a?"])
            .args(encoder_args(encoder, Quality::High, std::slice::from_ref(&filter), "p4"))
            .args(COLOR_TAGS)
            .args(capabilities().passthrough_timing())
            .args(["-g", "120", "-c:a", "copy", "-copyts", "-avoid_negative_ts", "make_zero", "-f", "mp4"])
            .arg(output)
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if !write(&capabilities().encoder) && !write(&VideoEncoder::X264) {
        bail!("ffmpeg could not fit {} into the rest of the recording", input.display());
    }
    Ok(())
}

/// Re-encodes `input` in software keeping only the video-time ranges
/// `kept` (the first video frame sits at `video_start` in the file): the
/// fallback when the studio render fails on a recording with cuts, so
/// paused or counted-down footage never ends up in the video.
pub fn cut_to_mp4(input: &Path, output: &Path, kept: &[(f64, f64)], video_start: f64) -> Result<()> {
    // A picture right on a cut is on one side of it only.
    let select = kept
        .iter()
        .map(|(a, b)| format!("gte(t,{:.4})*lt(t,{:.4})", a + video_start - 0.001, b + video_start - 0.001))
        .collect::<Vec<_>>()
        .join("+");
    let sound = format!("{},{}", crate::sound::WITHOUT_GAPS, crate::studio_render::audio_select(kept, video_start));
    let status = command()
        .args(["-loglevel", "error", "-y"])
        .args(KEEP_FILTERS)
        .arg("-i")
        .arg(input)
        .args(["-map", "0:v:0", "-map", "0:a?"])
        .args(["-vf", &format!("fps=source_fps,select='{select}',setpts=N/FRAME_RATE/TB")])
        .args(["-af", &sound])
        .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart", "-f", "mp4"])
        .arg(output)
        .stdout(Stdio::null())
        .status()
        .context("cannot run ffmpeg")?;
    if !status.success() {
        bail!("ffmpeg could not cut {}", input.display());
    }
    Ok(())
}

/// Repackages a capture without touching its video. The sound is copied too,
/// unless `audio_filter` changes it.
pub fn remux_to_mp4(input: &Path, output: &Path, audio_filter: Option<&str>) -> Result<()> {
    let mut cmd = command();
    cmd.args(["-loglevel", "error", "-y", "-i"])
        .arg(input)
        .args(["-map", "0", "-c", "copy"]);
    if let Some(filter) = audio_filter {
        cmd.args(["-af", filter, "-c:a", "aac", "-b:a", "192k"]);
    }
    let status = cmd
        .args(["-movflags", "+faststart", "-f", "mp4"])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .context("cannot run ffmpeg")?;
    if !status.success() {
        bail!("ffmpeg could not remux {}", input.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microphones_are_told_from_loudspeakers() {
        let listed = "Auto-detected sources for pulse:\n\
            \x20 alsa_output.pci-0000_06_00.6.analog-stereo.monitor [Monitor of Built-in Audio] (none)\n\
            * alsa_input.pci-0000_06_00.6.analog-stereo [Built-in Audio] (none)\n\
            \x20 alsa_input.usb-yeti-00.analog-stereo [Blue Yeti [studio]] (audio)\n";
        let mics = parse_mics(listed);
        let names: Vec<_> = mics.iter().map(|m| (m.name.as_str(), m.default)).collect();
        assert_eq!(names, [("Built-in Audio", true), ("Blue Yeti [studio]", false)]);

        let used = |chosen| mic_in_use(&mics, chosen).map(|m| m.name.as_str());
        assert_eq!(used(None), Some("Built-in Audio"));
        assert_eq!(used(Some("alsa_input.usb-yeti-00.analog-stereo")), Some("Blue Yeti [studio]"));
        assert_eq!(used(Some("alsa_input.unplugged")), Some("Built-in Audio"));
        assert!(parse_mics("Auto-detected sources for pulse:\nCannot list sources: Connection refused\n").is_empty());
    }

    #[test]
    fn a_torn_end_costs_only_the_last_fragment() {
        let part = |kind: &[u8; 4], len: usize| [&(len as u32 + 8).to_be_bytes()[..], kind, &vec![7; len]].concat();
        let start = [part(b"ftyp", 20), part(b"moov", 300)].concat();
        let whole = [start.clone(), part(b"moof", 90), part(b"mdat", 5000)].concat();
        let path = std::env::temp_dir().join(format!("hypergsr-torn-{}.mp4", std::process::id()));
        let left = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            drop_torn_end(&path).unwrap();
            std::fs::metadata(&path).unwrap().len() as usize
        };
        let next = [whole.clone(), part(b"moof", 90), part(b"mdat", 400)].concat();
        assert_eq!(left(&next), next.len());
        for torn in [3, 12, 50, 97, 110, 300] {
            assert_eq!(left(&next[..whole.len() + torn]), whole.len(), "{torn} bytes of the next fragment");
        }
        assert_eq!(left(&whole[..whole.len() - 1]), 0);
        assert_eq!(left(&[whole.clone(), part(b"mfra", 60)].concat()), whole.len() + 68);
        assert_eq!(left(b"not a video, but something else entirely"), 40);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn parses_ffmpeg_input_banner() {
        let text = "Input #0, matroska,webm, from 'a.mkv':\n  Metadata:\n    ENCODER         : Lavf60.16.100\n  Duration: 00:01:05.85, start: 0.000000, bitrate: 1795 kb/s\n  Stream #0:0: Video: h264 (Main), yuv420p(tv, bt470bg/unknown/unknown, progressive), 2560x1600 [SAR 1:1 DAR 8:5], 60 fps, 60 tbr, 1k tbn\n  Stream #0:1: Audio: aac (LC), 48000 Hz, stereo, fltp\n";
        let info = parse_probe(text).unwrap();
        assert_eq!((info.width, info.height), (2560, 1600));
        assert!((info.duration_sec - 65.85).abs() < 1e-6);
        assert!(info.has_audio && info.mp4_audio);
        assert_eq!(info.fps, Some(60.0));
        let camera = text.replace("00:01:05.85, start: 0.000000", "11:07:45.85, start: 40000.000000");
        assert!((parse_probe(&camera).unwrap().duration_sec - 65.85).abs() < 1e-6);
    }

    #[test]
    fn a_file_that_changed_is_looked_at_again() {
        let file = std::env::temp_dir().join(format!("hypergsr-look-again-{}.mp4", std::process::id()));
        let seconds = |sec: &str| {
            let mut make = command();
            make.args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "color=red:s=64x64:r=30", "-t", sec]).arg(&file);
            assert!(make.status().unwrap().success());
            (0..2).map(|_| probe_video(&file).unwrap().duration_sec.round()).collect::<Vec<_>>()
        };
        assert_eq!((seconds("1"), seconds("2")), (vec![1.0, 1.0], vec![2.0, 2.0]));
        std::fs::remove_file(&file).unwrap();
        assert!(probe_video(&file).is_err());
    }

    #[test]
    fn a_video_has_the_size_that_players_show() {
        // What FFmpeg says about a file, and about its first picture.
        let shown = |stored: &str, frame: &str| {
            let text = format!(
                "  Duration: 00:00:06.00, start: 0.000000, bitrate: 1 kb/s\n  \
                 Stream #0:0: Video: h264, yuv420p, {stored}, 30 fps\nOutput #0, null, to 'pipe:':\n\
                 [Parsed_showinfo_0 @ 0x1] n:   0 pts:      0 pts_time:0       duration:    512 fmt:yuv420p {frame} i:P\n"
            );
            let info = parse_probe(&text).unwrap();
            ((info.width, info.height), info.to_shown())
        };
        assert_eq!(shown("640x360", "cl:left sar:1/1 s:640x360"), ((640, 360), "scale=640:360".into()));
        assert_eq!(shown("640x360", "cl:left sar:1/1 s:360x640"), ((360, 640), "scale=360:640".into()), "turned");
        assert_eq!(shown("720x576", "cl:left sar:16/11 s:720x576"), ((1048, 576), "scale=1048:576".into()));
        assert_eq!(shown("720x480", "sar:8/9 s:720x480"), ((720, 540), "scale=720:540".into()));
        assert_eq!(shown("365x267", "sar:0/1 s:365x267"), ((364, 266), "scale=365:267,crop=364:266:0:0".into()));
        // An encoder's rounding is no reason to scale.
        assert_eq!(shown("1920x1080", "sar:405/404 s:1920x1080").1, "scale=1920:1080");
    }

    #[test]
    fn reads_how_a_video_stores_its_colours_and_when_it_starts() {
        let frame = |fmt: &str, colors: &str| {
            format!(
                "[Parsed_showinfo_0 @ 0x1] n:   0 pts:   1843 pts_time:0.12 duration: 256 fmt:{fmt} cl:left sar:1/1 \
                 s:1920x1080 i:P\n[Parsed_showinfo_0 @ 0x1] {colors}\n"
            )
        };
        let tv = |space: &str| format!("color_range:tv color_space:{space} color_primaries:bt709 color_trc:bt709");
        assert_eq!(first_pts(&frame("yuv420p", &tv("bt470bg"))), Some(0.12));
        let colors = |fmt: &str, colors: &str, size| parse_colors(&frame(fmt, colors), size);
        assert_eq!(colors("yuv420p", &tv("bt470bg"), (1920, 1080)), Colors::Ours);
        assert_eq!(colors("nv12", &tv("smpte170m"), (1920, 1080)), Colors::Ours);
        assert_eq!(colors("yuv420p", &tv("bt709"), (1920, 1080)), Colors::Hd);
        assert_eq!(colors("yuv420p10le", &tv("bt709"), (1920, 1080)), Colors::Stated);
        assert_eq!(colors("yuv420p", &tv("bt2020nc"), (1920, 1080)), Colors::Stated);
        assert_eq!(colors("yuvj420p", "color_range:pc color_space:bt470bg", (640, 480)), Colors::Stated);
        assert_eq!(colors("yuv420p", "color_range:unknown color_space:unknown", (1920, 1080)), Colors::Hd);
        assert_eq!(colors("yuvj420p", "color_range:pc color_space:unknown", (1920, 1080)), Colors::Unstated);
        assert_eq!(colors("yuv420p", "color_range:unknown color_space:unknown", (640, 480)), Colors::Ours);
    }

    #[test]
    fn a_picture_is_fitted_whole_and_stays_sharp_if_it_nearly_fits() {
        let fit = Fit::new((720, 720), (1280, 720));
        assert_eq!((fit.size, fit.corner), ((720, 720), (280, 0)));
        assert_eq!(fit.point((0.5, 1.0)), (0.5, 1.0));
        assert_eq!(fit.point((0.0, 0.0)), (280.0 / 1280.0, 0.0));
        let fit = Fit::new((2560, 1440), (1280, 800));
        assert_eq!((fit.size, fit.corner), ((1280, 720), (0, 40)));
        let fit = Fit::new((1270, 702), (1280, 720));
        assert_eq!((fit.size, fit.corner), ((1270, 702), (4, 8)));
        assert_eq!(Fit::new((640, 360), (1280, 720)).size, (1280, 720));
    }

    #[test]
    fn concat_list_quotes_paths_and_trims_segments() {
        let list = concat_list(&[
            Segment { path: PathBuf::from("/v/it's.part1.mp4"), end_sec: Some(64.9) },
            Segment { path: PathBuf::from("/v/b.mp4"), end_sec: None },
        ]);
        assert_eq!(
            list,
            "ffconcat version 1.0\nfile '/v/it'\\''s.part1.mp4'\noutpoint 64.900000\nfile '/v/b.mp4'\n"
        );
    }

    #[test]
    fn rejects_files_without_video() {
        assert!(parse_probe("  Duration: N/A\n  Stream #0:0: Audio: aac\n").is_err());
    }

    #[test]
    fn capture_args_mix_two_audio_sources_and_crop_regions() {
        let region = Region { x: 0.1, y: 0.2, w: 0.5, h: 0.5 };
        let args = capture_output_args(
            &VideoEncoder::Nvenc,
            Quality::High,
            60,
            AudioMode::Both,
            true,
            Some(region),
            &CaptureTarget::File(Path::new("/tmp/out.capture.mp4")),
        );
        let joined = args.join(" ");
        assert!(joined.contains("@DEFAULT_MONITOR@"));
        assert!(joined.contains("@DEFAULT_SOURCE@"));
        assert!(joined.contains("[2:a]highpass=f=80,afftdn"));
        assert!(joined.contains("amix=inputs=2"));
        assert!(joined.contains("-shortest"));
        assert!(joined.contains("crop=w=trunc(iw*0.50000/2)*2"));
        let o = CaptureTarget::File(Path::new("o.mp4"));
        let mic = capture_output_args(&VideoEncoder::X264, Quality::High, 30, AudioMode::Microphone, false, None, &o);
        assert!(mic.join(" ").contains("-map 1:a:0 -af anull,asetpts"));
        let plain = capture_output_args(&VideoEncoder::X264, Quality::High, 30, AudioMode::Off, true, None, &o);
        let ring = CaptureTarget::Ring { dir: Path::new("/r"), segment_sec: 2, count: 18 };
        let ring = capture_output_args(&VideoEncoder::X264, Quality::High, 30, AudioMode::Off, true, None, &ring).join(" ");
        assert!(ring.ends_with("-segment_time 2 -segment_wrap 18 /r/seg%03d.ts"), "{ring}");
        assert!(!ring.contains("movflags"));
        assert!(plain.join(" ").contains("crop=trunc(iw/2)*2:trunc(ih/2)*2"));
        assert!(!plain.join(" ").contains("-shortest"));
        assert_eq!(args.last().unwrap(), "/tmp/out.capture.mp4");
    }
}
