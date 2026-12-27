//! Scanning: reads the NTFS master file table when possible, otherwise walks folders.

mod mft;
mod walk;

use crate::tree::Tree;
use crate::win;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Progress {
    pub items: AtomicU64,
    pub bytes: AtomicU64,
    /// Work done and total, in arbitrary units. Total is 0 when unknown.
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

impl Progress {
    fn check(&self) -> io::Result<()> {
        if self.cancel.load(Relaxed) {
            Err(io::Error::new(io::ErrorKind::Interrupted, "Scan cancelled"))
        } else {
            Ok(())
        }
    }
}

pub struct Scan {
    pub tree: Tree,
    pub method: &'static str,
    /// Folders or records that could not be read.
    pub skipped: u64,
    pub note: Option<String>,
    pub elapsed: Duration,
}

/// Turns user input such as `c:`, `C:/Users` or `.` into an absolute path.
fn normalize(input: &str) -> io::Result<String> {
    let mut s = input.trim().trim_matches('"').replace('/', "\\");
    if s.len() == 2 && s.ends_with(':') {
        s.push('\\');
    }
    let mut p = std::path::absolute(&s)?.to_string_lossy().into_owned();
    while p.ends_with('\\') && !p.ends_with(":\\") {
        p.pop();
    }
    if !std::fs::metadata(&p)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotADirectory, "Not a folder"));
    }
    Ok(p)
}

pub fn scan(input: &str, force_walk: bool, progress: &Progress) -> io::Result<Scan> {
    let start = Instant::now();
    let path = normalize(input)?;
    let ntfs = win::file_system(&path).is_some_and(|f| f == "NTFS");
    let mut note = None;
    let is_drive = path.len() == 3 && path.ends_with(":\\");
    if is_drive && ntfs && !force_walk && win::is_elevated() {
        match mft::scan(&path, progress) {
            Ok((tree, skipped)) => {
                return Ok(Scan { tree, method: "MFT", skipped, note, elapsed: start.elapsed() });
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
            Err(e) => note = Some(format!("Fast MFT scan failed ({e}); walked the folders instead")),
        }
        progress.items.store(0, Relaxed);
        progress.bytes.store(0, Relaxed);
        progress.total.store(0, Relaxed);
    }
    let (tree, skipped) = walk::scan(&path, ntfs, progress)?;
    Ok(Scan { tree, method: "folder walk", skipped, note, elapsed: start.elapsed() })
}
