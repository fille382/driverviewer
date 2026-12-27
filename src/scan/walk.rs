//! Parallel directory walk. Works without administrator rights and on any file system.

use super::Progress;
use crate::tree::{DIR, Entry, HARDLINK, LINK, NONE, Tree, push_name};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_NO_MORE_FILES};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FileIdBothDirectoryInfo,
    GetFileInformationByHandleEx,
};

struct Item {
    name: String,
    size: u64,
    alloc: u64,
    mtime: u64,
    file_id: u64,
    flags: u8,
    /// Folder number if this is a folder, else `NONE`.
    dir: u32,
}

struct Walker<'a> {
    progress: &'a Progress,
    next_dir: AtomicU32,
    skipped: AtomicU64,
    /// (folder number, its contents)
    found: Mutex<Vec<(u32, Vec<Item>)>>,
}

pub fn scan(root: &str, dedupe_links: bool, progress: &Progress) -> io::Result<(Tree, u64)> {
    let walker = Walker {
        progress,
        next_dir: AtomicU32::new(1),
        skipped: AtomicU64::new(0),
        found: Mutex::new(Vec::new()),
    };
    // The \\?\ prefix lifts the 260 character path limit.
    let start = match root.strip_prefix("\\\\") {
        Some(rest) if !root.starts_with("\\\\?\\") => PathBuf::from(format!("\\\\?\\UNC\\{rest}")),
        Some(_) => PathBuf::from(root),
        None => PathBuf::from(format!("\\\\?\\{root}")),
    };
    // Report an unreadable starting folder instead of showing an empty result.
    let items = list(&start)?;
    rayon::scope(|s| walker.process(s, start, 0, items));
    progress.check()?;

    let found = walker.found.into_inner().unwrap();
    let dirs = walker.next_dir.into_inner() as usize;
    let mut names = Vec::new();
    let mut entries =
        vec![Entry { name_off: 0, name_len: 0, flags: DIR, parent: NONE, size: 0, alloc: 0, mtime: 0 }];
    let mut dir_entry = vec![NONE; dirs];
    dir_entry[0] = 0;
    let mut seen = HashSet::new();
    let mut parents = vec![NONE];
    for (parent, items) in found {
        for mut it in items {
            if it.dir != NONE {
                dir_entry[it.dir as usize] = entries.len() as u32;
            } else if dedupe_links && it.alloc > 0 && it.file_id != 0 && !seen.insert(it.file_id) {
                it.size = 0;
                it.alloc = 0;
                it.flags |= HARDLINK;
            }
            let (name_off, name_len) = push_name(&mut names, &it.name);
            parents.push(parent);
            entries.push(Entry {
                name_off,
                name_len,
                flags: it.flags,
                parent: NONE,
                size: it.size,
                alloc: it.alloc,
                mtime: it.mtime,
            });
        }
    }
    for (e, p) in entries.iter_mut().zip(parents).skip(1) {
        e.parent = dir_entry[p as usize];
    }
    let skipped = walker.skipped.into_inner();
    Ok((Tree::build(names, entries, 0, root.to_string()), skipped))
}

impl<'a> Walker<'a> {
    fn visit<'s>(&'s self, s: &rayon::Scope<'s>, path: PathBuf, dir: u32) {
        if self.progress.cancel.load(Relaxed) {
            return;
        }
        match list(&path) {
            Ok(items) => self.process(s, path, dir, items),
            Err(_) => {
                self.skipped.fetch_add(1, Relaxed);
            }
        }
    }

    fn process<'s>(&'s self, s: &rayon::Scope<'s>, path: PathBuf, dir: u32, mut items: Vec<Item>) {
        self.progress.items.fetch_add(items.len() as u64, Relaxed);
        self.progress.bytes.fetch_add(items.iter().map(|i| i.alloc).sum(), Relaxed);
        for it in &mut items {
            if it.flags & DIR != 0 {
                it.dir = self.next_dir.fetch_add(1, Relaxed);
                if it.flags & LINK == 0 {
                    let (child, id) = (path.join(&it.name), it.dir);
                    s.spawn(move |s| self.visit(s, child, id));
                }
            }
        }
        self.found.lock().unwrap().push((dir, items));
    }
}

fn list(path: &Path) -> io::Result<Vec<Item>> {
    let dir = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    match list_fast(&dir) {
        Err(e) if e.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) => list_portable(path),
        r => r,
    }
}

/// Lists a folder with allocation sizes and file ids in a single system call per 64 KiB.
fn list_fast(dir: &File) -> io::Result<Vec<Item>> {
    let mut buf = vec![0u64; 8192];
    let bytes = buf.len() * 8;
    let mut items = Vec::new();
    loop {
        // SAFETY: the handle is open and `buf` is a writable, 8-byte aligned buffer of `bytes` bytes.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.as_raw_handle(),
                FileIdBothDirectoryInfo,
                buf.as_mut_ptr().cast(),
                bytes as u32,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(items) } else { Err(e) };
        }
        // SAFETY: any initialized u64 buffer may be viewed as bytes.
        let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), bytes) };
        parse_listing(raw, &mut items);
    }
}

/// Decodes a chain of FILE_ID_BOTH_DIR_INFO structures.
fn parse_listing(raw: &[u8], items: &mut Vec<Item>) {
    let u32_at = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_le_bytes(raw[o..o + 8].try_into().unwrap());
    let mut at = 0;
    while at + 104 <= raw.len() {
        let name_len = u32_at(at + 60) as usize;
        let Some(name) = raw.get(at + 104..at + 104 + name_len) else { return };
        let name: Vec<u16> = name.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let name = String::from_utf16_lossy(&name);
        if name != "." && name != ".." {
            let attrs = u32_at(at + 56);
            let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
            items.push(Item {
                name,
                size: if is_dir { 0 } else { u64_at(at + 40) },
                alloc: if is_dir { 0 } else { u64_at(at + 48) },
                mtime: u64_at(at + 24),
                file_id: u64_at(at + 96),
                // For reparse points the EaSize field holds the reparse tag.
                flags: flags(attrs, u32_at(at + 64)),
                dir: NONE,
            });
        }
        match u32_at(at) {
            0 => return,
            n => at += n as usize,
        }
    }
}

fn flags(attrs: u32, tag: u32) -> u8 {
    const NAME_SURROGATE: u32 = 0x2000_0000;
    let mut f = 0;
    if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
        f |= DIR;
    }
    // Links lead elsewhere; online-only cloud folders would be downloaded if opened.
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 && tag & NAME_SURROGATE != 0
        || attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0
    {
        f |= LINK;
    }
    f
}

/// Fallback for file systems that lack the fast query. Allocation is estimated.
fn list_portable(path: &Path) -> io::Result<Vec<Item>> {
    let mut items = Vec::new();
    for e in std::fs::read_dir(path)? {
        let e = e?;
        let Ok(m) = e.metadata() else { continue };
        let is_dir = m.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0;
        let tag = if e.file_type()?.is_symlink() { 0x2000_0000 } else { 0 };
        let size = if is_dir { 0 } else { m.file_size() };
        items.push(Item {
            name: e.file_name().to_string_lossy().into_owned(),
            size,
            alloc: size.next_multiple_of(4096),
            mtime: m.last_write_time(),
            file_id: 0,
            flags: flags(m.file_attributes(), tag),
            dir: NONE,
        });
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_real_folder() {
        let base = std::env::temp_dir().join(format!("driverviewer-test-{}", std::process::id()));
        let deep = base.join("sub").join("x".repeat(120)).join("y".repeat(120));
        let long = |p: &Path| PathBuf::from(format!("\\\\?\\{}", p.display()));
        std::fs::create_dir_all(long(&deep)).unwrap();
        std::fs::write(base.join("a.bin"), vec![1u8; 100_000]).unwrap();
        std::fs::write(long(&deep.join("å.txt")), vec![1u8; 5000]).unwrap();
        std::fs::hard_link(base.join("a.bin"), base.join("sub").join("link.bin")).unwrap();

        let result = scan(base.to_str().unwrap(), true, &Progress::default());
        let cancelled = Progress::default();
        cancelled.cancel.store(true, Relaxed);
        let stopped = scan(base.to_str().unwrap(), true, &cancelled);
        std::fs::remove_dir_all(long(&base)).unwrap();

        let (tree, skipped) = result.unwrap();
        let r = tree.node(tree.root);
        assert_eq!(skipped, 0);
        assert_eq!((r.files, r.dirs), (3, 3));
        assert_eq!(r.size, 105_000, "hard linked data is counted once");
        assert!(r.alloc >= r.size);
        let nodes = tree.descendants(tree.root);
        assert!(nodes.iter().any(|&i| tree.name(i) == "å.txt"));
        assert_eq!(nodes.iter().filter(|&&i| tree.node(i).flags & HARDLINK != 0).count(), 1);
        assert!(stopped.is_err());
    }

    #[test]
    fn missing_folder_is_an_error() {
        assert!(scan("C:\\no\\such\\folder", true, &Progress::default()).is_err());
    }
}
