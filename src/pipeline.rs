//! pull → encode → push, each stage on its own thread so USB and GPU work overlap.
use crate::adb::{Phone, RemoteFile, sh_quote};
use crate::ffmpeg::{self, Encoder, Probe};
use crate::store::{self, Entry, Journal, Settings};
use anyhow::{Result, bail};
use smol::channel::{Sender, bounded};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    Queued,
    Pulling,
    Encoding,
    Uploading,
    Done { new_size: u64, on_phone: bool },
    Kept(&'static str),
    Skipped(&'static str),
    Failed(String),
    Canceled,
}

impl Stage {
    pub fn is_final(&self) -> bool {
        !matches!(self, Stage::Queued | Stage::Pulling | Stage::Encoding | Stage::Uploading)
    }
}

pub enum Msg {
    Update { id: usize, stage: Stage, progress: f32 },
    /// A verified compressed file now exists at `out`; `local` is our copy of the original.
    Compressed { id: usize, out: PathBuf, local: PathBuf },
    Finished,
}

pub struct Run {
    pub phone: Arc<Phone>,
    pub settings: Settings,
    pub encoder: Encoder,
    pub cancel: Arc<AtomicBool>,
    pub journal: Arc<Mutex<Journal>>,
    pub tx: Sender<Msg>,
}

struct Pulled {
    id: usize,
    file: RemoteFile,
    local: PathBuf,
    probe: Probe,
}

pub struct Encoded {
    pub id: usize,
    pub file: RemoteFile,
    pub local: PathBuf,
    pub out: PathBuf,
    pub new_size: u64,
}

/// `/sdcard/DCIM/Camera/a.mp4` → `DCIM/Camera/a.mp4`, with characters Windows rejects replaced.
pub fn rel_path(remote: &str) -> PathBuf {
    let r = ["/sdcard/", "/storage/emulated/0/"].iter().find_map(|p| remote.strip_prefix(p)).unwrap_or(remote);
    r.split('/')
        .filter(|c| !c.is_empty() && *c != "..")
        .map(|c| c.replace(['<', '>', ':', '"', '|', '?', '*', '\\'], "_"))
        .collect()
}

pub fn original_path(work: &Path, remote: &str) -> PathBuf {
    work.join("originals").join(rel_path(remote))
}

pub fn output_path(work: &Path, remote: &str) -> PathBuf {
    let rel = rel_path(remote);
    work.join("compressed").join(&rel).with_file_name(mp4_name(&rel.file_name().unwrap_or_default().to_string_lossy()))
}

fn set_local_mtime(path: &Path, mtime: i64) -> std::io::Result<()> {
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime.max(0) as u64);
    std::fs::File::options().write(true).open(path)?.set_modified(t)
}

/// Compressed name: `a.mp4` stays, `a.mov` becomes `a_mov.mp4` so it can't clash with a sibling `a.mp4`.
pub fn mp4_name(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("mp4") => format!("{stem}.mp4"),
        Some((stem, ext)) => format!("{stem}_{}.mp4", ext.to_lowercase()),
        None => format!("{name}.mp4"),
    }
}

impl Run {
    fn send(&self, id: usize, stage: Stage, progress: f32) {
        let _ = self.tx.send_blocking(Msg::Update { id, stage, progress });
    }

    /// Only emits when the whole percent changes, so a 4 GB pull doesn't flood the UI.
    fn progress(&self, id: usize, stage: Stage) -> impl FnMut(f32) + '_ {
        let mut last = -1;
        move |p| {
            let pct = (p * 100.0) as i32;
            if pct != last {
                last = pct;
                self.send(id, stage.clone(), p);
            }
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn fail(&self, id: usize, file: &RemoteFile, e: anyhow::Error) {
        if self.cancelled() {
            return self.send(id, Stage::Canceled, 0.0);
        }
        let log = self.settings.work_dir.join("errors.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = writeln!(f, "==== {} | {}\n{e:#}\n", file.path, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
        }
        self.send(id, Stage::Failed(format!("{e:#}").lines().next().unwrap_or("").to_string()), 0.0);
    }

    fn record(&self, path: &str, entry: Option<Entry>) {
        let mut j = self.journal.lock().unwrap();
        match entry {
            Some(e) => j.done.insert(path.to_string(), e),
            None => j.done.remove(path),
        };
        let _ = store::save(&store::journal_path(), &*j);
    }

    /// Journals the untouched original and drops our local copy of it (unless the user wants backups).
    fn finish_untouched(&self, id: usize, file: &RemoteFile, local: &Path, stage: Stage) {
        self.record(&file.path, Some(Entry { size: file.size, mtime: file.mtime }));
        if !self.settings.keep_originals {
            let _ = std::fs::remove_file(local);
        }
        self.send(id, stage, 1.0);
    }

    pub fn run(self, jobs: Vec<(usize, RemoteFile)>) {
        let (pulled_tx, pulled_rx) = bounded::<Pulled>(1);
        let (encoded_tx, encoded_rx) = bounded::<Encoded>(1);
        let this = &self;
        std::thread::scope(|s| {
            s.spawn(move || {
                for (id, file) in jobs {
                    if this.cancelled() {
                        break;
                    }
                    match this.pull(id, &file) {
                        Ok(Some(p)) => {
                            if pulled_tx.send_blocking(p).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => this.fail(id, &file, e),
                    }
                }
            });
            s.spawn(move || {
                while let Ok(p) = pulled_rx.recv_blocking() {
                    let (id, file) = (p.id, p.file.clone());
                    match this.encode(p) {
                        Ok(Some(e)) => {
                            if encoded_tx.send_blocking(e).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => this.fail(id, &file, e),
                    }
                }
            });
            s.spawn(move || {
                while let Ok(e) = encoded_rx.recv_blocking() {
                    let (id, file) = (e.id, e.file.clone());
                    if let Err(err) = this.replace_on_phone(e) {
                        this.fail(id, &file, err);
                    }
                }
            });
        });
        let _ = self.tx.send_blocking(Msg::Finished);
    }

    /// Push already-compressed files back, for runs done with "replace on phone" off.
    pub fn replace_later(self, items: Vec<Encoded>) {
        for mut e in items {
            let (id, file) = (e.id, e.file.clone());
            if self.cancelled() {
                break; // untouched rows keep their "compressed" status and can be replaced later
            }
            let r = std::fs::metadata(&e.out).map_err(anyhow::Error::from).and_then(|m| {
                e.new_size = m.len();
                self.replace_on_phone(e)
            });
            if let Err(err) = r {
                self.fail(id, &file, err);
            }
        }
        let _ = self.tx.send_blocking(Msg::Finished);
    }

    fn pull(&self, id: usize, file: &RemoteFile) -> Result<Option<Pulled>> {
        let local = original_path(&self.settings.work_dir, &file.path);
        std::fs::create_dir_all(local.parent().unwrap())?;
        // A complete copy from an earlier, interrupted run is reused.
        if std::fs::metadata(&local).map(|m| m.len()) .ok() != Some(file.size) {
            self.send(id, Stage::Pulling, 0.0);
            let part = local.with_extension("part");
            let mut report = self.progress(id, Stage::Pulling);
            let size = file.size.max(1) as f32;
            if let Err(e) = self.phone.pull(&file.path, &part, |n| report(n as f32 / size)) {
                let _ = std::fs::remove_file(&part);
                return Err(e);
            }
            if std::fs::metadata(&part)?.len() != file.size {
                let _ = std::fs::remove_file(&part);
                bail!("pulled file size does not match the phone's");
            }
            std::fs::rename(&part, &local)?;
            set_local_mtime(&local, file.mtime)?;
        }
        let probe = ffmpeg::probe(&local)?;
        // Samsung slow-mo keeps its speed-ramp edit in private atoms that a re-encode would drop.
        if probe.fps.max(probe.capture_fps) > 61.0 {
            self.finish_untouched(id, file, &local, Stage::Skipped("slow-motion / high frame rate"));
            return Ok(None);
        }
        Ok(Some(Pulled { id, file: file.clone(), local, probe }))
    }

    fn encode(&self, p: Pulled) -> Result<Option<Encoded>> {
        if self.cancelled() {
            bail!("canceled");
        }
        let out = output_path(&self.settings.work_dir, &p.file.path);
        std::fs::create_dir_all(out.parent().unwrap())?;
        let tmp = out.with_extension("tmp.mp4");
        self.send(p.id, Stage::Encoding, 0.0);
        let args = ffmpeg::encode_args(&p.local, &tmp, &p.probe, self.encoder, self.settings.quality, self.settings.max_res);
        let result = ffmpeg::encode(&args, p.probe.duration, &self.cancel, self.progress(p.id, Stage::Encoding))
            .and_then(|_| p.probe.location.as_deref().map_or(Ok(()), |l| ffmpeg::add_location(&tmp, l)))
            .and_then(|_| ffmpeg::verify(&p.probe, &ffmpeg::probe(&tmp)?));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        let new_size = std::fs::metadata(&tmp)?.len();
        if new_size as f64 > p.file.size as f64 * 0.95 {
            let _ = std::fs::remove_file(&tmp);
            self.finish_untouched(p.id, &p.file, &p.local, Stage::Kept("already small"));
            return Ok(None);
        }
        std::fs::rename(&tmp, &out)?;
        set_local_mtime(&out, p.file.mtime)?;
        let _ = self.tx.send_blocking(Msg::Compressed { id: p.id, out: out.clone(), local: p.local.clone() });
        if !self.settings.replace_on_phone {
            self.finish_untouched(p.id, &p.file, &p.local, Stage::Done { new_size, on_phone: false });
            return Ok(None);
        }
        Ok(Some(Encoded { id: p.id, file: p.file, local: p.local, out, new_size }))
    }

    fn replace_on_phone(&self, e: Encoded) -> Result<()> {
        if self.cancelled() {
            bail!("canceled");
        }
        // Never overwrite a phone file that changed after we copied it.
        if self.phone.size_of(&e.file.path)? != Some(e.file.size) {
            bail!("the original on the phone changed or was removed since it was copied");
        }
        let (dir, name) = e.file.path.rsplit_once('/').unwrap_or(("", &e.file.path));
        let is_mp4 = name.to_lowercase().ends_with(".mp4");
        let mut target = e.file.path.clone();
        if !is_mp4 {
            let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
            target = format!("{dir}/{stem}.mp4");
            if self.phone.size_of(&target)?.is_some() {
                target = format!("{dir}/{}", mp4_name(name));
            }
        }
        let tmp = format!("{dir}/.wring_{}.tmp", target.rsplit('/').next().unwrap());

        self.send(e.id, Stage::Uploading, 0.0);
        let mut report = self.progress(e.id, Stage::Uploading);
        let size = e.new_size.max(1) as f32;
        let pushed = self.phone.push(&e.out, &tmp, |n| report(n as f32 / size)).and_then(|_| {
            match self.phone.size_of(&tmp)? {
                Some(n) if n == e.new_size => Ok(()),
                n => bail!("upload incomplete: phone has {n:?} bytes, expected {}", e.new_size),
            }
        });
        if let Err(err) = pushed {
            let _ = self.phone.shell(&format!("rm -f {}", sh_quote(&tmp)));
            return Err(err);
        }
        if let Err(err) = self.phone.set_mtime(&tmp, e.file.mtime) {
            self.fail_soft(&e.file, err); // the gallery still dates it from the video's own creation_time
        }
        // From here the original is replaced: mv is atomic on the same filesystem.
        self.phone.shell(&format!("mv -f {} {}", sh_quote(&tmp), sh_quote(&target)))?;
        if target != e.file.path {
            self.phone.shell(&format!("rm -f {}", sh_quote(&e.file.path)))?;
            self.phone.media_scan(&e.file.path);
            self.record(&e.file.path, None);
        }
        self.phone.media_scan(&target);
        self.record(&target, Some(Entry { size: e.new_size, mtime: e.file.mtime }));
        if !self.settings.keep_originals {
            let _ = std::fs::remove_file(&e.local);
        }
        self.send(e.id, Stage::Done { new_size: e.new_size, on_phone: true }, 1.0);
        Ok(())
    }

    fn fail_soft(&self, file: &RemoteFile, e: anyhow::Error) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.settings.work_dir.join("errors.log")) {
            let _ = writeln!(f, "==== {} (warning)\n{e:#}\n", file.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(rel_path("/sdcard/DCIM/Camera/a.mp4"), Path::new("DCIM").join("Camera").join("a.mp4"));
        assert_eq!(rel_path("/storage/emulated/0/Movies/x:y.mov"), Path::new("Movies").join("x_y.mov"));
        assert_eq!(rel_path("/sdcard/../etc/a.mp4"), Path::new("etc").join("a.mp4"));
        assert_eq!(mp4_name("a.MP4"), "a.mp4");
        assert_eq!(mp4_name("a.MOV"), "a_mov.mp4");
    }
}
