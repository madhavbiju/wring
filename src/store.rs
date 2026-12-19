use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Quality {
    Smaller,
    Balanced,
    Better,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum MaxRes {
    Original,
    P1080,
    P720,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    pub quality: Quality,
    pub max_res: MaxRes,
    pub replace_on_phone: bool,
    pub keep_originals: bool,
    pub folders: Vec<String>,
    pub custom_folder: String,
    pub work_dir: PathBuf,
    /// None = follow the OS.
    pub dark: Option<bool>,
}

pub const PRESET_FOLDERS: [&str; 3] = [
    "/sdcard/DCIM/Camera",
    "/sdcard/DCIM/Screen recordings",
    "/sdcard/Movies",
];

impl Default for Settings {
    fn default() -> Self {
        Self {
            quality: Quality::Balanced,
            max_res: MaxRes::P1080,
            replace_on_phone: false,
            keep_originals: true,
            folders: vec![PRESET_FOLDERS[0].into()],
            custom_folder: String::new(),
            work_dir: dirs::video_dir()
                .or_else(dirs::home_dir)
                .unwrap_or_else(|| PathBuf::from("."))
                .join("Wring"),
            dark: None,
        }
    }
}

/// What the phone holds at `path` after we handled it, so a rescan can tell it is done.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry {
    pub size: u64,
    pub mtime: i64,
}

#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Journal {
    #[serde(flatten)]
    pub done: HashMap<String, Entry>,
}

impl Journal {
    pub fn is_done(&self, path: &str, size: u64, mtime: i64) -> bool {
        self.done.get(path) == Some(&Entry { size, mtime })
    }
}

fn config_dir() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join("Wring");
    // One-time carry-over of settings and journal from the app's old name.
    let old = base.join("OwnItBack");
    if !dir.exists() && old.is_dir() {
        let _ = std::fs::rename(&old, &dir);
    }
    dir
}

pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn journal_path() -> PathBuf {
    config_dir().join("journal.json")
}

/// Missing or unreadable files fall back to defaults: settings are not worth failing startup over.
pub fn load<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Write-then-rename so a crash never leaves a half-written journal.
pub fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path).with_context(|| format!("saving {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_roundtrip_and_match() {
        let dir = std::env::temp_dir().join(format!("wring-journal-{}", std::process::id()));
        let path = dir.join("journal.json");
        let mut j = Journal::default();
        j.done.insert("/sdcard/DCIM/Camera/a.mp4".into(), Entry { size: 10, mtime: 5 });
        save(&path, &j).unwrap();
        let j: Journal = load(&path);
        assert!(j.is_done("/sdcard/DCIM/Camera/a.mp4", 10, 5));
        assert!(!j.is_done("/sdcard/DCIM/Camera/a.mp4", 11, 5)); // file changed since
        assert!(!j.is_done("/sdcard/DCIM/Camera/b.mp4", 10, 5));
        std::fs::remove_dir_all(dir).ok();
    }
}
