use crate::store::{MaxRes, Quality};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

/// Bundled binary next to the executable (or in a macOS bundle's Resources), else from PATH.
pub fn locate(name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for cand in [dir.join(&file), dir.join("resources").join(&file), dir.join("../Resources").join(&file)] {
            if cand.is_file() {
                return cand;
            }
        }
    }
    PathBuf::from(file)
}

pub fn command(name: &str) -> Command {
    #[allow(unused_mut)] // only mutated on Windows
    let mut c = Command::new(locate(name));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    c
}

/// Version of a bundled tool for the About dialog, e.g. "9.1"; None if it can't run.
pub fn tool_version(name: &str) -> Option<String> {
    let out = command(name).arg(if name == "adb" { "version" } else { "-version" }).output().ok()?;
    parse_version(name, &String::from_utf8_lossy(&out.stdout))
}

fn parse_version(name: &str, out: &str) -> Option<String> {
    if name == "adb" {
        // "Android Debug Bridge version 1.0.41\nVersion 37.0.2-16765528"
        out.lines().find_map(|l| l.strip_prefix("Version ")).map(|v| v.split('-').next().unwrap_or(v).to_string())
    } else {
        // "ffmpeg version 9.1 Copyright (c) ..."
        out.lines().next()?.split_whitespace().nth(2).map(String::from)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Probe {
    pub codec: String,
    /// Display size, rotation already applied.
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub capture_fps: f64,
    pub duration: f64,
    pub video_streams: usize,
    pub audio_streams: usize,
    pub audio_codec: String,
    /// ISO 6709 GPS string, e.g. `+12.9716+077.5946/`.
    pub location: Option<String>,
}

fn ratio(s: &str) -> f64 {
    match s.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.parse::<f64>().unwrap_or(0.0), d.parse::<f64>().unwrap_or(0.0));
            if d > 0.0 { n / d } else { 0.0 }
        }
        None => s.parse().unwrap_or(0.0),
    }
}

pub fn parse_probe(json: &[u8]) -> Result<Probe> {
    let v: Value = serde_json::from_slice(json)?;
    let streams = v["streams"].as_array().cloned().unwrap_or_default();
    let kind = |k: &'static str| streams.iter().filter(move |s| s["codec_type"] == k);
    let video = kind("video")
        .find(|s| s["disposition"]["attached_pic"] != 1)
        .ok_or_else(|| anyhow!("no video stream"))?;
    let rotation = video["side_data_list"]
        .as_array()
        .and_then(|l| l.iter().find_map(|d| d["rotation"].as_i64()))
        .unwrap_or(0);
    let (w, h) = (video["width"].as_u64().unwrap_or(0) as u32, video["height"].as_u64().unwrap_or(0) as u32);
    let (width, height) = if rotation.rem_euclid(180) == 90 { (h, w) } else { (w, h) };
    let tags = &v["format"]["tags"];
    Ok(Probe {
        codec: video["codec_name"].as_str().unwrap_or("").into(),
        width,
        height,
        fps: ratio(video["avg_frame_rate"].as_str().unwrap_or("0")),
        capture_fps: tags["com.android.capture.fps"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0),
        duration: v["format"]["duration"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0),
        video_streams: kind("video").count(),
        audio_streams: kind("audio").count(),
        audio_codec: kind("audio").next().and_then(|a| a["codec_name"].as_str()).unwrap_or("").into(),
        location: tags["location"].as_str().filter(|l| !l.is_empty()).map(String::from),
    })
}

pub fn probe(path: &Path) -> Result<Probe> {
    let out = command("ffprobe")
        .args(["-v", "error", "-of", "json", "-show_streams", "-show_format"])
        .arg(path)
        .output()
        .context("running ffprobe")?;
    if !out.status.success() {
        bail!("ffprobe: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    parse_probe(&out.stdout)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    VideoToolbox,
    Nvenc,
    Qsv,
    Amf,
    X265,
}

impl Encoder {
    const ALL: [Encoder; 5] = [Self::VideoToolbox, Self::Nvenc, Self::Qsv, Self::Amf, Self::X265];

    pub fn name(self) -> &'static str {
        match self {
            Self::VideoToolbox => "hevc_videotoolbox",
            Self::Nvenc => "hevc_nvenc",
            Self::Qsv => "hevc_qsv",
            Self::Amf => "hevc_amf",
            Self::X265 => "libx265",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::VideoToolbox => "Apple VideoToolbox (GPU)",
            Self::Nvenc => "NVIDIA NVENC (GPU)",
            Self::Qsv => "Intel Quick Sync (GPU)",
            Self::Amf => "AMD AMF (GPU)",
            Self::X265 => "x265 (CPU, slow)",
        }
    }

    /// Codec + quality args. "Balanced" = the original script: HandBrake nvenc_h265_10bit, -q 25, preset medium (= NVENC p4).
    pub fn args(self, q: Quality) -> Vec<String> {
        let i = q as usize; // Smaller, Balanced, Better
        let a: Vec<String> = match self {
            Self::VideoToolbox => vec!["-q:v".into(), ["50", "58", "66"][i].into()],
            Self::Nvenc => ["-preset", "p4", "-rc", "vbr", "-b:v", "0", "-cq", ["28", "25", "22"][i]]
                .map(String::from)
                .into(),
            Self::Qsv => vec!["-global_quality".into(), ["28", "25", "22"][i].into()],
            Self::Amf => ["-rc", "cqp", "-qp_i", ["28", "25", "22"][i], "-qp_p", ["30", "27", "24"][i]]
                .map(String::from)
                .into(),
            Self::X265 => ["-preset", "medium", "-crf", ["28", "25", "22"][i]].map(String::from).into(),
        };
        let pix = if self == Self::X265 { "yuv420p10le" } else { "p010le" };
        [vec!["-c:v".into(), self.name().into()], a, vec!["-pix_fmt".into(), pix.into(), "-profile:v".into(), "main10".into()]]
            .concat()
    }

    /// First encoder that can actually encode a 10-bit frame on this machine (a listed encoder can still lack the GPU).
    pub fn detect() -> Option<Encoder> {
        Self::ALL.into_iter().find(|e| {
            command("ffmpeg")
                .args(["-hide_banner", "-v", "error", "-f", "lavfi", "-i", "color=black:s=256x256:d=0.1", "-frames:v", "1"])
                .args(e.args(Quality::Balanced))
                .args(["-f", "null", "-"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
    }
}

/// Fit display size inside long x short caps, keep aspect, even dims. None = no scaling needed.
pub fn target_dims(w: u32, h: u32, max: MaxRes) -> Option<(u32, u32)> {
    let (long_cap, short_cap) = match max {
        MaxRes::Original => return None,
        MaxRes::P1080 => (1920.0, 1080.0),
        MaxRes::P720 => (1280.0, 720.0),
    };
    let (long, short) = (w.max(h) as f64, w.min(h) as f64);
    let f = (long_cap / long).min(short_cap / short);
    if f >= 1.0 || w == 0 || h == 0 {
        return None;
    }
    let even = |x: f64| ((x * f / 2.0).round() as u32 * 2).max(2);
    Some((even(w as f64), even(h as f64)))
}

pub fn encode_args(src: &Path, dst: &Path, p: &Probe, enc: Encoder, q: Quality, max: MaxRes) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-y", "-v", "error", "-i"].map(String::from).into();
    a.push(src.to_string_lossy().into());
    a.extend(["-map", "0:v:0", "-map", "0:a?"].map(String::from));
    a.extend(enc.args(q));
    if let Some((w, h)) = target_dims(p.width, p.height, max) {
        a.extend(["-vf".into(), format!("scale={w}:{h}")]);
    }
    // mp4 accepts these as-is; anything else (e.g. PCM from some phones) becomes AAC.
    let copy = ["aac", "mp3", "opus", "ac3", "eac3", "flac", "alac"].contains(&p.audio_codec.as_str());
    a.extend(if copy { ["-c:a", "copy"].map(String::from).to_vec() } else { ["-c:a", "aac", "-b:a", "192k"].map(String::from).to_vec() });
    // use_metadata_tags keeps Samsung's make/model/version keys but drops the ©xyz GPS atom Android reads;
    // add_location() puts that back. No +faststart: moov must stay last so that patch moves no sample offsets.
    a.extend(
        ["-tag:v", "hvc1", "-map_metadata", "0", "-movflags", "+use_metadata_tags", "-f", "mov", "-progress", "pipe:1", "-nostats"]
            .map(String::from),
    );
    a.push(dst.to_string_lossy().into());
    a
}

/// Runs ffmpeg, reporting 0..1 progress. Kills it and errors if `cancel` is set.
pub fn encode(args: &[String], duration: f64, cancel: &AtomicBool, mut on_progress: impl FnMut(f32)) -> Result<()> {
    let mut child = command("ffmpeg")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting ffmpeg")?;
    let mut stderr = child.stderr.take().unwrap();
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        stderr.read_to_string(&mut s).ok();
        s
    });
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        if cancel.load(Ordering::Relaxed) {
            child.kill().ok();
            child.wait().ok();
            bail!("canceled");
        }
        if let Some(us) = line?.strip_prefix("out_time_us=").and_then(|v| v.parse::<f64>().ok())
            && duration > 0.0
        {
            on_progress((us / 1e6 / duration).clamp(0.0, 1.0) as f32);
        }
    }
    let status = child.wait()?;
    let err = err_reader.join().unwrap_or_default();
    if cancel.load(Ordering::Relaxed) {
        bail!("canceled");
    }
    if !status.success() {
        let tail: Vec<&str> = err.lines().rev().take(15).collect();
        bail!("ffmpeg failed ({status}):\n{}", tail.into_iter().rev().collect::<Vec<_>>().join("\n"));
    }
    Ok(())
}

fn box_at(buf: &[u8], pos: usize) -> Option<(usize, [u8; 4])> {
    let size = u32::from_be_bytes(buf.get(pos..pos + 4)?.try_into().ok()?) as usize;
    let kind = buf.get(pos + 4..pos + 8)?.try_into().ok()?;
    (size >= 8 && pos + size <= buf.len()).then_some((size, kind))
}

/// Appends a QuickTime `©xyz` GPS atom to moov/udta (creating udta if needed).
/// Only touches the trailing moov box, so it requires moov to be the file's last top-level box.
pub fn add_location(path: &Path, iso6709: &str) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let len = f.metadata()?.len();
    // Walk top-level box headers to find moov without reading mdat.
    let (mut pos, mut moov) = (0u64, None);
    while pos + 8 <= len {
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(&mut h[..8])?;
        let mut size = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        if size == 1 {
            f.read_exact(&mut h[8..])?;
            size = u64::from_be_bytes(h[8..].try_into().unwrap());
        } else if size == 0 {
            size = len - pos;
        }
        if size < 8 {
            bail!("corrupt box at {pos}");
        }
        if &h[4..8] == b"moov" {
            moov = Some((pos, size));
        }
        pos += size;
    }
    let Some((mpos, msize)) = moov else { bail!("no moov box") };
    if mpos + msize != len || msize > u32::MAX as u64 / 2 {
        bail!("moov is not the last box; cannot add GPS safely");
    }
    let mut m = vec![0u8; msize as usize];
    f.seek(SeekFrom::Start(mpos))?;
    f.read_exact(&mut m)?;

    let s = iso6709.as_bytes();
    let mut xyz = Vec::with_capacity(12 + s.len());
    xyz.extend(((12 + s.len()) as u32).to_be_bytes());
    xyz.extend(b"\xa9xyz");
    xyz.extend((s.len() as u16).to_be_bytes());
    xyz.extend(0x15c7u16.to_be_bytes()); // packed language code "eng", as phones write it
    xyz.extend(s);

    let mut p = 8;
    let mut udta = None;
    while let Some((size, kind)) = box_at(&m, p) {
        if &kind == b"udta" {
            udta = Some((p, size));
        }
        p += size;
    }
    match udta {
        Some((up, usize_)) => {
            m.splice(up + usize_..up + usize_, xyz.iter().copied());
            m[up..up + 4].copy_from_slice(&((usize_ + xyz.len()) as u32).to_be_bytes());
        }
        None => {
            m.extend(((8 + xyz.len()) as u32).to_be_bytes());
            m.extend(b"udta");
            m.extend(&xyz);
        }
    }
    let new_len = m.len() as u32;
    m[..4].copy_from_slice(&new_len.to_be_bytes());
    f.seek(SeekFrom::Start(mpos))?;
    f.write_all(&m)?;
    f.sync_all()?;
    Ok(())
}

/// Output must be a complete, playable copy of the source.
pub fn verify(src: &Probe, out: &Probe) -> Result<()> {
    if (src.duration - out.duration).abs() > 0.5_f64.max(src.duration * 0.005) {
        bail!("duration mismatch: {:.2}s vs {:.2}s", src.duration, out.duration);
    }
    if out.video_streams != 1 || out.audio_streams != src.audio_streams {
        bail!("stream count mismatch");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("ffmpeg", "ffmpeg version 9.1 Copyright (c) 2000-2026").as_deref(), Some("9.1"));
        assert_eq!(parse_version("adb", "Android Debug Bridge version 1.0.41\nVersion 37.0.2-16765528\n").as_deref(), Some("37.0.2"));
        assert_eq!(parse_version("adb", ""), None);
    }

    #[test]
    fn dims() {
        assert_eq!(target_dims(3840, 2160, MaxRes::P1080), Some((1920, 1080)));
        assert_eq!(target_dims(2160, 3840, MaxRes::P1080), Some((1080, 1920)));
        assert_eq!(target_dims(4000, 3000, MaxRes::P1080), Some((1440, 1080)));
        assert_eq!(target_dims(1920, 1080, MaxRes::P1080), None);
        assert_eq!(target_dims(1920, 1080, MaxRes::P720), Some((1280, 720)));
        assert_eq!(target_dims(3840, 2160, MaxRes::Original), None);
        assert_eq!(target_dims(1081, 1921, MaxRes::P1080).map(|(w, h)| w % 2 + h % 2), Some(0));
    }

    #[test]
    fn probe_rotation_swaps_dims() {
        let j = br#"{"streams":[
            {"codec_type":"video","codec_name":"h264","width":3840,"height":2160,"avg_frame_rate":"30000/1001",
             "side_data_list":[{"side_data_type":"Display Matrix","rotation":-90}]},
            {"codec_type":"audio","codec_name":"aac"}],
          "format":{"duration":"12.5","tags":{"com.android.capture.fps":"240.0"}}}"#;
        let p = parse_probe(j).unwrap();
        assert_eq!((p.width, p.height), (2160, 3840));
        assert!((p.fps - 29.97).abs() < 0.01);
        assert_eq!(p.capture_fps, 240.0);
        assert_eq!((p.duration, p.audio_streams, p.audio_codec.as_str()), (12.5, 1, "aac"));
    }

    #[test]
    fn args_scale_and_audio() {
        let p = Probe { width: 2160, height: 3840, duration: 1.0, audio_codec: "pcm_s16le".into(), ..Default::default() };
        let a = encode_args(Path::new("in.mov"), Path::new("out.mp4"), &p, Encoder::Nvenc, Quality::Balanced, MaxRes::P1080).join(" ");
        assert!(a.contains("-vf scale=1080:1920"));
        assert!(a.contains("-preset p4") && a.contains("-cq 25"));
        assert!(a.contains("-c:a aac"));
    }

    /// End-to-end on a synthetic phone-like clip. Skips when ffmpeg is not installed.
    #[test]
    fn encode_keeps_metadata_and_orientation() {
        let Some(enc) = Encoder::detect() else { return };
        let dir = std::env::temp_dir().join(format!("wring-enc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (plain, src, out) = (dir.join("plain.mp4"), dir.join("src.mp4"), dir.join("out.mp4"));
        let run = |args: &[&str]| assert!(command("ffmpeg").args(args).status().unwrap().success());
        run(&["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=1280x720:r=30:d=3", "-f", "lavfi", "-i", "sine=d=3",
              "-c:v", "libx264", "-c:a", "aac", plain.to_str().unwrap()]);
        // Phone-style: landscape pixels + 90° display matrix + date + GPS.
        run(&["-v", "error", "-y", "-display_rotation:v:0", "90", "-i", plain.to_str().unwrap(), "-c", "copy",
              "-metadata", "creation_time=2024-05-01T10:20:30Z", "-metadata", "location=+12.9716+077.5946/",
              "-metadata", "com.android.model=SM-S921B", "-movflags", "+use_metadata_tags",
              "-f", "mov", src.to_str().unwrap()]);
        let sp = probe(&src).unwrap();
        assert_eq!((sp.width, sp.height), (720, 1280));
        let args = encode_args(&src, &out, &sp, enc, Quality::Balanced, MaxRes::P720);
        let mut last = 0.0;
        encode(&args, sp.duration, &AtomicBool::new(false), |p| last = p).unwrap();
        add_location(&out, sp.location.as_deref().unwrap()).unwrap();
        let op = probe(&out).unwrap();
        verify(&sp, &op).unwrap();
        assert_eq!((op.width, op.height, op.codec.as_str()), (720, 1280, "hevc"));
        assert!(last > 0.5);
        let bytes = std::fs::read(&out).unwrap();
        // Android looks for moov/udta/©xyz specifically.
        let child = |buf: &[u8], start: usize, end: usize, kind: &[u8; 4]| {
            let mut p = start;
            while let Some((size, k)) = box_at(&buf[..end], p) {
                if &k == kind {
                    return Some((p, size));
                }
                p += size;
            }
            None
        };
        let (mp, ms) = child(&bytes, 0, bytes.len(), b"moov").expect("moov");
        let (up, us) = child(&bytes, mp + 8, mp + ms, b"udta").expect("udta");
        let (xp, xs) = child(&bytes, up + 8, up + us, b"\xa9xyz").expect("GPS atom missing from moov/udta");
        assert_eq!(&bytes[xp + 12..xp + xs], b"+12.9716+077.5946/");
        let tags = command("ffprobe").args(["-v", "error", "-show_entries", "format_tags=creation_time", "-of", "csv=p=0"])
            .arg(&out).output().unwrap().stdout;
        assert!(String::from_utf8_lossy(&tags).starts_with("2024-05-01T10:20:30"));
        assert_eq!(op.location.as_deref(), Some("+12.9716+077.5946/"));
        let model = command("ffprobe").args(["-v", "error", "-show_entries", "format_tags=com.android.model", "-of", "csv=p=0"])
            .arg(&out).output().unwrap().stdout;
        assert_eq!(String::from_utf8_lossy(&model).trim(), "SM-S921B", "device tag lost");
        // Patched file must still decode end to end.
        assert!(command("ffmpeg").args(["-v", "error", "-i"]).arg(&out).args(["-f", "null", "-"]).status().unwrap().success());
        std::fs::remove_dir_all(dir).ok();
    }
}
