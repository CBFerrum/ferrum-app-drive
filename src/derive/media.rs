//! Video through ffmpeg (design S7, 2.7): a poster, a web copy and subtitles, from an ffmpeg the operator provides
//! (`FERRUM_DRIVE_FFMPEG`, the path of an `ffmpeg` with its `ffprobe` beside it; empty: no video work). Each run has a
//! scratch directory of its own, the demuxer forced from the file's type (so playlists and concatenations that follow
//! paths and addresses inside a file are never used), only the `file` protocol, and the limits a helper has; one video
//! job runs at a time on a replica.

use super::{Output, Source, Stop, limits, parse_in_helper};
use ferrum_kernel::helper::Limits;
use ferrum_kernel::{Ctx, Error, Kernel};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

/// The longest video, in seconds, and how large a web copy may be.
const LONGEST: f64 = 3.0 * 3600.0;
const WEB_COPY: u64 = 1 << 30;

/// The ffmpeg program, when the operator set one.
pub(crate) fn ffmpeg() -> Option<PathBuf> {
    ferrum_kernel::env::var("FERRUM_DRIVE_FFMPEG").map(|p| PathBuf::from(p.trim())).filter(|p| !p.as_os_str().is_empty())
}

fn ffprobe(ffmpeg: &Path) -> PathBuf {
    ffmpeg.with_file_name("ffprobe")
}

/// One video job at a time on this replica.
fn one_at_a_time() -> &'static tokio::sync::Semaphore {
    static ONE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    ONE.get_or_init(|| tokio::sync::Semaphore::new(1))
}

/// A scratch directory, removed when the run ends however it ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Scratch> {
        let dir = std::env::temp_dir().join(format!("drive-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir)?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The demuxer a file is read with, from its type: never guessed from its bytes.
fn demuxer(content_type: &str, name: &str) -> Option<&'static str> {
    Some(match content_type {
        "video/mp4" | "video/quicktime" | "audio/mp4" => "mov",
        "video/webm" | "video/x-matroska" => "matroska",
        "video/x-msvideo" => "avi",
        "video/mp2t" => "mpegts",
        "video/ogg" => "ogg",
        _ if name.to_lowercase().ends_with(".srt") => "srt",
        _ => return None,
    })
}

/// Runs `program` with `args` in `dir` inside the operator's sandbox (the same command the file helpers run in, with `{dir}`
/// and `{program}` filled in), its output read to the end (at most `limits.max_output` bytes of stdout). Without a sandbox
/// nothing is run: ffmpeg reads hostile bytes, so there is one rule for every parser, and the result is skipped. Memory and
/// processor limits are the sandbox's; the wall time and the size of what ffmpeg writes (`-fs`) are Drive's.
async fn run(k: &Kernel, program: &Path, args: &[String], dir: &Path, limits: Limits) -> Result<Vec<u8>, Stop> {
    let sandbox = k.settings.helper_sandbox.clone().unwrap_or_default();
    if sandbox.is_empty() {
        return Err(Stop::Skipped(ferrum_kernel::helper::NOT_CONFIGURED.into()));
    }
    let fill = |w: &String| w.replace("{dir}", &dir.to_string_lossy()).replace("{program}", &program.to_string_lossy());
    let words: Vec<String> = sandbox.iter().map(fill).chain([program.to_string_lossy().into_owned()]).chain(args.iter().cloned()).collect();
    let mut cmd = tokio::process::Command::new(&words[0]);
    cmd.args(&words[1..]).env_clear().current_dir(dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| Error::Unavailable(format!("ffmpeg could not start: {e}")))?;
    let mut out = child.stdout.take().ok_or_else(|| Error::internal("ffmpeg's output"))?;
    let read = async {
        let mut buf = Vec::new();
        (&mut out).take(limits.max_output as u64).read_to_end(&mut buf).await?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((buf, status))
    };
    match tokio::time::timeout(Duration::from_secs(limits.wall_secs), read).await {
        Err(_) => Err(Stop::Failed(format!("video processing took longer than {} seconds on this file", limits.wall_secs))),
        Ok(Err(e)) => Err(Stop::Retry(Error::internal(e))),
        Ok(Ok((buf, status))) if status.success() => Ok(buf),
        Ok(Ok(_)) => Err(Stop::Failed("this file could not be read as a video".into())),
    }
}

/// The source in the scratch directory, and what ffprobe says of it: `(path, demuxer, duration_s, width, height)`.
async fn prepare(k: &Kernel, ctx: &Ctx, source: Uuid, src: &Source, dir: &Scratch, probe: bool) -> Result<(PathBuf, &'static str, f64, i64, i64), Stop> {
    let Some(ffmpeg) = ffmpeg() else { return Err(Stop::Skipped("video processing is not set up".into())) };
    let Some(format) = demuxer(&src.content_type, &src.name) else { return Err(Stop::Failed(format!("{} is not a video type Drive reads", src.content_type))) };
    let path = dir.0.join("source");
    let mut file = tokio::fs::File::create(&path).await.map_err(Error::internal)?;
    k.read_file_to(ctx, source, &mut file).await?;
    drop(file);
    if !probe {
        return Ok((path, format, 0.0, 0, 0));
    }
    let args: Vec<String> = ["-v", "error", "-print_format", "json", "-show_format", "-show_streams", "-f", format, "-protocol_whitelist", "file", "-i"]
        .iter()
        .map(|s| s.to_string())
        .chain([path.to_string_lossy().into_owned()])
        .collect();
    let said = run(k, &ffprobe(&ffmpeg), &args, &dir.0, Limits { memory_mb: 512, cpu_secs: 20, wall_secs: 20, max_output: 4 << 20 }).await?;
    let info: Value = serde_json::from_slice(&said).map_err(|_| Stop::Failed("this file could not be read as a video".into()))?;
    let duration = info["format"]["duration"].as_str().and_then(|d| d.parse::<f64>().ok()).unwrap_or(0.0);
    let video = info["streams"].as_array().and_then(|s| s.iter().find(|s| s["codec_type"] == "video")).cloned();
    let Some(video) = video else { return Err(Stop::Failed("this file has no video".into())) };
    if duration > LONGEST {
        return Err(Stop::Failed("the video is longer than 3 hours".into()));
    }
    Ok((path, format, duration, video["width"].as_i64().unwrap_or(0), video["height"].as_i64().unwrap_or(0)))
}

fn common(format: &str, input: &Path) -> Vec<String> {
    ["-nostdin", "-hide_banner", "-y", "-threads", "2", "-protocol_whitelist", "file", "-f", format, "-i"]
        .iter()
        .map(|s| s.to_string())
        .chain([input.to_string_lossy().into_owned()])
        .collect()
}

/// A poster (one frame at a tenth of the way in, at most 30 seconds in, drawn at 1600) or subtitles (a text track as
/// WebVTT, or an SRT file as WebVTT), as bytes.
pub(crate) async fn make(k: &Kernel, ctx: &Ctx, source: Uuid, kind: super::Kind, spec: &Value, src: &Source) -> Result<Output, Stop> {
    sandboxed(k)?;
    let _one = one_at_a_time().acquire().await.map_err(Error::internal)?;
    let dir = Scratch::new().map_err(Error::internal)?;
    let ffmpeg = ffmpeg().ok_or_else(|| Stop::Skipped("video processing is not set up".into()))?;
    let subtitles = kind == super::Kind::Subtitles;
    let (input, format, duration, width, height) = prepare(k, ctx, source, src, &dir, !(subtitles && src.name.to_lowercase().ends_with(".srt"))).await?;
    let work = Limits { memory_mb: 1024, cpu_secs: 60, wall_secs: 120, max_output: 8 << 20 };
    if subtitles {
        let out = dir.0.join("out.vtt");
        let mut args = common(format, &input);
        if format != "srt" {
            args.extend(["-map".into(), format!("0:s:{}", spec["track"].as_i64().unwrap_or(0))]);
        }
        args.extend(["-f".into(), "webvtt".into(), out.to_string_lossy().into_owned()]);
        run(k, &ffmpeg, &args, &dir.0, work).await?;
        let bytes = tokio::fs::read(&out).await.map_err(|_| Stop::Failed("this file has no such text track".into()))?;
        return Ok(Output { bytes, content_type: "text/vtt".into(), facts: json!({"track": spec["track"]}) });
    }
    let at = (duration * 0.1).min(30.0);
    let frame = dir.0.join("frame.jpg");
    let mut args = common(format, &input);
    args.splice(3..3, ["-ss".to_string(), format!("{at:.2}")]);
    args.extend(["-frames:v".into(), "1".into(), "-f".into(), "image2".into(), "-vcodec".into(), "mjpeg".into(), frame.to_string_lossy().into_owned()]);
    run(k, &ffmpeg, &args, &dir.0, work).await?;
    let bytes = tokio::fs::read(&frame).await.map_err(|_| Stop::Failed("no picture could be taken from this video".into()))?;
    // Drawn at 1600 by the helper, as every picture is.
    let mut poster = parse_in_helper(k, json!({"op": "picture", "side": 1600}), &bytes, limits("picture")).await?;
    poster.facts = json!({"duration_s": duration, "width": width, "height": height});
    Ok(poster)
}

/// Nothing reads a video outside the operator's sandbox: without one, the result is skipped with the platform's words
/// (asked first: it is what the operator must set up for every file helper, ffmpeg or not).
fn sandboxed(k: &Kernel) -> Result<(), Stop> {
    if k.settings.helper_sandbox.as_ref().is_none_or(|w| w.is_empty()) {
        return Err(Stop::Skipped(ferrum_kernel::helper::NOT_CONFIGURED.into()));
    }
    Ok(())
}

/// One place the platform's `keep_file_from` is called: what is kept from a source inherits the source's scan state (the
/// platform reads it from the source's id and refuses an infected source; derived bytes are not scanned again).
async fn keep(k: &Kernel, ctx: &Ctx, source: Uuid, src: &Source, name: &str, content_type: &str, path: &Path) -> Result<Uuid, Stop> {
    let attach = src.entity.as_deref().zip(src.record);
    let kept = k.keep_file_from(ctx, attach, name, content_type, path, Some(source)).await?;
    Ok(kept["id"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| Error::internal("the file store returned no id"))?)
}

/// A web copy: H.264 and AAC in an MP4 of at most 1280 pixels, ready to start playing at once, kept from its file.
pub(crate) async fn web_video(k: &Kernel, ctx: &Ctx, source: Uuid, src: &Source) -> Result<(Uuid, Value), Stop> {
    sandboxed(k)?;
    let _one = one_at_a_time().acquire().await.map_err(Error::internal)?;
    let dir = Scratch::new().map_err(Error::internal)?;
    let ffmpeg = ffmpeg().ok_or_else(|| Stop::Skipped("video processing is not set up".into()))?;
    let encoder = encoder(k, &ffmpeg, &dir.0).await.ok_or_else(|| Stop::Skipped("this ffmpeg has no H.264 encoder".into()))?;
    let (input, format, duration, width, height) = prepare(k, ctx, source, src, &dir, true).await?;
    let out = dir.0.join("out.mp4");
    let mut args = common(format, &input);
    for a in [
        "-c:v",
        encoder,
        "-preset",
        "veryfast",
        "-crf",
        "23",
        "-vf",
        "scale='min(1280,iw)':-2",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-movflags",
        "+faststart",
        "-fs",
        &WEB_COPY.to_string(),
    ] {
        args.push(a.to_string());
    }
    args.push(out.to_string_lossy().into_owned());
    run(k, &ffmpeg, &args, &dir.0, Limits { memory_mb: 2048, cpu_secs: 1800, wall_secs: 3600, max_output: 1 << 20 }).await?;
    let name = format!("{}.web_video.mp4", crate::content::stem(&src.name, false));
    let file = keep(k, ctx, source, src, &name, "video/mp4", &out).await?;
    Ok((file, json!({"duration_s": duration, "width": width, "height": height})))
}

/// Which H.264 encoder this ffmpeg has, read once per process.
async fn encoder(k: &Kernel, ffmpeg: &Path, dir: &Path) -> Option<&'static str> {
    static ENCODERS: tokio::sync::OnceCell<Option<&'static str>> = tokio::sync::OnceCell::const_new();
    // Only an answer is kept: a run that could not be made (no sandbox yet) is asked again next time.
    ENCODERS
        .get_or_try_init(|| async {
            let args = ["-hide_banner".to_string(), "-encoders".to_string()];
            let said = run(k, ffmpeg, &args, dir, Limits { memory_mb: 256, cpu_secs: 10, wall_secs: 10, max_output: 1 << 20 }).await.map_err(|_| ())?;
            let text = String::from_utf8_lossy(&said).into_owned();
            Ok::<_, ()>(["libx264", "libopenh264"].into_iter().find(|e| text.contains(e)))
        })
        .await
        .ok()
        .copied()
        .flatten()
}
