use adb_client::ADBDeviceExt;
use adb_client::server::{ADBServer, DeviceState};
use adb_client::server_device::ADBServerDevice;
use anyhow::{Context, Result, anyhow, bail};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
    pub mtime: i64,
}

impl RemoteFile {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

pub struct Phone {
    dev: ADBServerDevice,
    pub serial: String,
    pub model: String,
}

/// POSIX single-quote a string for the device shell.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Parses `stat -c '%s|%Y|%n'` lines.
pub fn parse_stat_lines(out: &str) -> Vec<RemoteFile> {
    out.lines()
        .filter_map(|l| {
            let mut it = l.trim_end_matches('\r').splitn(3, '|');
            Some(RemoteFile {
                size: it.next()?.parse().ok()?,
                mtime: it.next()?.parse().ok()?,
                path: it.next()?.to_string(),
            })
        })
        .collect()
}

/// Folder → (video count, total bytes), biggest first.
pub fn group_by_dir(files: &[RemoteFile]) -> Vec<(String, usize, u64)> {
    let mut m: std::collections::HashMap<&str, (usize, u64)> = Default::default();
    for f in files {
        let e = m.entry(f.path.rsplit_once('/').map_or("/", |(d, _)| d)).or_default();
        e.0 += 1;
        e.1 += f.size;
    }
    let mut v: Vec<_> = m.into_iter().map(|(d, (n, b))| (d.to_string(), n, b)).collect();
    v.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    v
}

const VIDEO_EXT: &str = "\\( -iname '*.mp4' -o -iname '*.mov' -o -iname '*.mkv' -o -iname '*.3gp' \\)";

/// Calls `on(bytes_so_far)` as data flows through.
struct Counting<T, F> {
    inner: T,
    n: u64,
    on: F,
}

impl<T: Write, F: FnMut(u64)> Write for Counting<T, F> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let k = self.inner.write(buf)?;
        self.n += k as u64;
        (self.on)(self.n);
        Ok(k)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<T: Read, F: FnMut(u64)> Read for Counting<T, F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.n += k as u64;
        (self.on)(self.n);
        Ok(k)
    }
}

impl Phone {
    /// Starts the bundled adb server if needed and picks the first authorized phone.
    pub fn connect() -> Result<Phone> {
        let adb = crate::ffmpeg::locate("adb").to_string_lossy().into_owned();
        let mut server = ADBServer::new_from_path(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5037), Some(adb));
        let devices = server.devices().context("could not reach adb (is it installed?)")?;
        let Some(d) = devices.iter().find(|d| d.state == DeviceState::Device) else {
            if devices.iter().any(|d| d.state == DeviceState::Unauthorized) {
                bail!("Unlock your phone and tap \"Allow\" on the USB debugging prompt.");
            }
            bail!("No phone found. Plug it in over USB with USB debugging turned on.");
        };
        let dev = server.get_device_by_name(&d.identifier)?;
        let mut phone = Phone { dev, serial: d.identifier.clone(), model: String::new() };
        phone.model = phone.shell("getprop ro.product.model").map(|s| s.trim().to_string()).unwrap_or_default();
        Ok(phone)
    }

    /// Exit code, stdout, stderr.
    pub fn shell_raw(&self, cmd: &str) -> Result<(u8, String, String)> {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = self.dev.shell_command(cmd, Some(&mut out), Some(&mut err))?.unwrap_or(0);
        Ok((code, String::from_utf8_lossy(&out).into(), String::from_utf8_lossy(&err).into()))
    }

    pub fn shell(&self, cmd: &str) -> Result<String> {
        let (code, out, err) = self.shell_raw(cmd)?;
        if code != 0 {
            bail!("`{cmd}` failed ({code}): {}", err.trim());
        }
        Ok(out)
    }

    pub fn free_bytes(&self) -> Option<u64> {
        let out = self.shell("stat -f -c '%a %S' /sdcard").ok()?;
        let mut it = out.split_whitespace().map(|v| v.parse::<u64>().ok());
        Some(it.next()?? * it.next()??)
    }

    /// One round trip for every video under `dirs`, skipping hidden files and folders.
    pub fn scan(&self, dirs: &[String]) -> Result<Vec<RemoteFile>> {
        let dirs: Vec<String> = dirs.iter().map(|d| sh_quote(d.trim_end_matches('/'))).collect();
        let cmd = format!("find {} -type f ! -path '*/.*' {VIDEO_EXT} -exec stat -c '%s|%Y|%n' {{}} +", dirs.join(" "));
        // find exits non-zero when one folder is missing but still lists the others.
        let (_, out, err) = self.shell_raw(&cmd)?;
        let mut files = parse_stat_lines(&out);
        // Overlapping picks (DCIM and DCIM/Camera) would list a file twice.
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files.dedup_by(|a, b| a.path == b.path);
        if files.is_empty() && !err.trim().is_empty() && out.trim().is_empty() && !err.contains("No such file") {
            bail!("scan failed: {}", err.trim());
        }
        Ok(files)
    }

    /// Every folder in shared storage holding videos. Skips Android/ (app data) and hidden folders.
    pub fn video_folders(&self) -> Result<Vec<(String, usize, u64)>> {
        let cmd = format!(
            "cd /sdcard && find . \\( -path ./Android -o -name '.?*' \\) -prune -o -type f {VIDEO_EXT} -exec stat -c '%s|%Y|%n' {{}} +"
        );
        let (_, out, _) = self.shell_raw(&cmd)?;
        let mut files = parse_stat_lines(&out);
        for f in &mut files {
            f.path = format!("/sdcard/{}", f.path.trim_start_matches("./"));
        }
        Ok(group_by_dir(&files))
    }

    pub fn size_of(&self, path: &str) -> Result<Option<u64>> {
        let (code, out, _) = self.shell_raw(&format!("stat -c %s {}", sh_quote(path)))?;
        Ok(if code == 0 { out.trim().parse().ok() } else { None })
    }

    pub fn pull(&self, remote: &str, local: &Path, on_bytes: impl FnMut(u64)) -> Result<()> {
        let file = BufWriter::with_capacity(1 << 20, File::create(local)?);
        let mut w = Counting { inner: file, n: 0, on: on_bytes };
        self.dev.pull(remote, &mut w).map_err(|e| anyhow!("pull {remote}: {e}"))?;
        w.flush()?;
        w.inner.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        Ok(())
    }

    pub fn push(&self, local: &Path, remote: &str, on_bytes: impl FnMut(u64)) -> Result<()> {
        let mut r = Counting { inner: BufReader::with_capacity(1 << 20, File::open(local)?), n: 0, on: on_bytes };
        self.dev.push(&mut r, remote).map_err(|e| anyhow!("push {remote}: {e}"))
    }

    /// adb's sync protocol stamps pushed files with "now"; put the recording time back.
    pub fn set_mtime(&self, path: &str, mtime: i64) -> Result<()> {
        self.shell(&format!("touch -m -d @{mtime} {}", sh_quote(path))).map(drop)
    }

    pub fn media_scan(&self, path: &str) {
        // shortcut: paths with '#' or '%' are not URI-encoded; the gallery picks them up on its next full scan instead.
        let uri = sh_quote(&format!("file://{path}"));
        let _ = self.shell(&format!("am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d {uri}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("/sdcard/DCIM/Screen recordings"), "'/sdcard/DCIM/Screen recordings'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn stat_lines() {
        let f = parse_stat_lines("123|1700000000|/sdcard/DCIM/Camera/a b|c.mp4\r\ngarbage\n5|1|/x.mov\n");
        assert_eq!(f.len(), 2);
        assert_eq!(f[0], RemoteFile { path: "/sdcard/DCIM/Camera/a b|c.mp4".into(), size: 123, mtime: 1700000000 });
        assert_eq!(f[0].name(), "a b|c.mp4");
    }

    #[test]
    fn grouping() {
        let f = |p: &str, size| RemoteFile { path: p.into(), size, mtime: 0 };
        let g = group_by_dir(&[f("/sdcard/A/x.mp4", 1), f("/sdcard/B/y.mp4", 5), f("/sdcard/A/z.mp4", 2)]);
        assert_eq!(g, vec![("/sdcard/B".into(), 1, 5), ("/sdcard/A".into(), 2, 3)]);
    }
}
