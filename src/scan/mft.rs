//! Reads the NTFS master file table straight from the volume. Needs administrator rights.
//!
//! Every file on an NTFS volume has a fixed-size record in the MFT holding its names, parent
//! folder and sizes, so one sequential read of the table replaces walking every folder.

use super::Progress;
use crate::tree::{DIR, Entry, HARDLINK, NONE, Tree, push_name};
use rayon::prelude::*;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::Ordering::Relaxed;
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};

const ROOT_RECORD: u32 = 5;
const BAD_CLUSTERS_RECORD: u32 = 8;
const REF_MASK: u64 = 0xFFFF_FFFF_FFFF;
const SECTOR: usize = 512;
const BATCH: usize = 16 << 20;

const STANDARD_INFORMATION: u32 = 0x10;
const ATTRIBUTE_LIST: u32 = 0x20;
const FILE_NAME: u32 = 0x30;
const DATA: u32 = 0x80;

trait Volume: Sync {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
}

impl Volume for File {
    fn read_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.seek_read(buf, offset)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[n..];
            offset += n as u64;
        }
        Ok(())
    }
}

struct Geometry {
    cluster: u64,
    record: usize,
    mft_start: u64,
    mft_len: u64,
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

pub fn scan(root: &str, progress: &Progress) -> io::Result<(Tree, u64)> {
    let volume = OpenOptions::new()
        .access_mode(GENERIC_READ)
        .share_mode(7)
        .open(format!("\\\\.\\{}", root.trim_end_matches('\\')))?;
    let mut info = NTFS_VOLUME_DATA_BUFFER::default();
    let mut returned = 0;
    // SAFETY: the handle is open and the output buffer is a valid struct of the stated size.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            (&raw mut info).cast(),
            size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let geometry = Geometry {
        cluster: info.BytesPerCluster as u64,
        record: info.BytesPerFileRecordSegment as usize,
        mft_start: info.MftStartLcn as u64 * info.BytesPerCluster as u64,
        mft_len: info.MftValidDataLength as u64,
    };
    read_table(&volume, &geometry, root, progress)
}

// ---- Low-level decoding. All reads are bounds checked, since the data comes raw from disk. ----

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// Undoes NTFS's torn-write protection: the last two bytes of each sector are stored in the header.
fn fixup(rec: &mut [u8]) -> Option<()> {
    let off = u16_at(rec, 4)? as usize;
    let count = u16_at(rec, 6)? as usize;
    let check = u16_at(rec, off)?;
    for i in 1..count {
        let end = i * SECTOR;
        if u16_at(rec, end - 2)? != check {
            return None;
        }
        let original = u16_at(rec, off + i * 2)?;
        rec[end - 2..end].copy_from_slice(&original.to_le_bytes());
    }
    Some(())
}

struct Attr<'a> {
    kind: u32,
    raw: &'a [u8],
}

impl<'a> Attr<'a> {
    fn non_resident(&self) -> bool {
        self.raw[8] != 0
    }
    fn is_named(&self) -> bool {
        self.raw[9] != 0
    }
    fn value(&self) -> Option<&'a [u8]> {
        let len = u32_at(self.raw, 0x10)? as usize;
        let off = u16_at(self.raw, 0x14)? as usize;
        self.raw.get(off..off.checked_add(len)?)
    }
    fn first_cluster(&self) -> Option<u64> {
        u64_at(self.raw, 0x10)
    }
    /// (logical size, bytes occupied on disk)
    fn sizes(&self) -> Option<(u64, u64)> {
        if !self.non_resident() {
            // Stored inside the MFT record itself.
            return Some((u32_at(self.raw, 0x10)? as u64, 0));
        }
        if self.first_cluster()? != 0 {
            return Some((0, 0)); // continuation; the first piece holds the sizes
        }
        let compressed_or_sparse = u16_at(self.raw, 0x0C)? & 0x80FF != 0;
        let alloc = u64_at(self.raw, if compressed_or_sparse { 0x40 } else { 0x28 })?;
        Some((u64_at(self.raw, 0x30)?, alloc))
    }
}

fn attributes(rec: &[u8]) -> impl Iterator<Item = Attr<'_>> {
    let mut at = u16_at(rec, 0x14).unwrap_or(0) as usize;
    std::iter::from_fn(move || {
        let kind = u32_at(rec, at)?;
        if kind == u32::MAX {
            return None;
        }
        let len = u32_at(rec, at + 4)? as usize;
        if len < 0x18 {
            return None;
        }
        let raw = rec.get(at..at.checked_add(len)?)?;
        at += len;
        Some(Attr { kind, raw })
    })
}

/// A contiguous piece of a file: byte length and byte position on the volume (None = sparse).
type Run = (u64, Option<u64>);

fn decode_runs(attr: &Attr, cluster: u64) -> Option<Vec<Run>> {
    let mut at = u16_at(attr.raw, 0x20)? as usize;
    let mut lcn = 0i64;
    let mut runs = Vec::new();
    loop {
        let head = *attr.raw.get(at)?;
        if head == 0 {
            return Some(runs);
        }
        let (len_size, off_size) = ((head & 15) as usize, (head >> 4) as usize);
        if len_size > 8 || off_size > 8 {
            return None;
        }
        let len_bytes = attr.raw.get(at + 1..at + 1 + len_size)?;
        let off_bytes = attr.raw.get(at + 1 + len_size..at + 1 + len_size + off_size)?;
        let len = len_bytes.iter().rev().fold(0u64, |v, &b| v << 8 | b as u64);
        let place = if off_size == 0 {
            None
        } else {
            let sign = if off_bytes[off_size - 1] & 0x80 != 0 { -1i64 } else { 0 };
            lcn = lcn.checked_add(off_bytes.iter().rev().fold(sign, |v, &b| v << 8 | b as i64))?;
            Some(u64::try_from(lcn).ok()?.checked_mul(cluster)?)
        };
        runs.push((len.checked_mul(cluster)?, place));
        at += 1 + len_size + off_size;
    }
}

/// Reads from a file described by `runs`.
fn read_runs(vol: &impl Volume, runs: &[Run], mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    for &(len, place) in runs {
        if buf.is_empty() {
            break;
        }
        if offset >= len {
            offset -= len;
            continue;
        }
        let n = (len - offset).min(buf.len() as u64) as usize;
        let (head, tail) = buf.split_at_mut(n);
        match place {
            Some(p) => vol.read_at(head, p + offset)?,
            None => head.fill(0),
        }
        buf = tail;
        offset = 0;
    }
    if buf.is_empty() { Ok(()) } else { Err(bad("the MFT is shorter than expected")) }
}

/// Finds where the MFT itself lives. Record 0 describes it, possibly continued in other records.
fn mft_runs(vol: &impl Volume, g: &Geometry) -> io::Result<Vec<Run>> {
    let broken = || bad("could not decode the MFT's own record");
    let mut rec = vec![0u8; g.record];
    vol.read_at(&mut rec, g.mft_start)?;
    if !rec.starts_with(b"FILE") {
        return Err(broken());
    }
    fixup(&mut rec).ok_or_else(broken)?;
    let is_data = |a: &Attr| a.kind == DATA && !a.is_named() && a.non_resident();
    let first = attributes(&rec).find(is_data).ok_or_else(broken)?;
    let mut runs = decode_runs(&first, g.cluster).ok_or_else(broken)?;

    let list = match attributes(&rec).find(|a| a.kind == ATTRIBUTE_LIST) {
        None => None,
        Some(list) if list.non_resident() => {
            let size = list.sizes().ok_or_else(broken)?.0;
            if size > 1 << 20 {
                return Err(broken());
            }
            let place = decode_runs(&list, g.cluster).ok_or_else(broken)?;
            // Volume reads must cover whole sectors.
            let mut data = vec![0u8; (size as usize).next_multiple_of(g.cluster as usize)];
            read_runs(vol, &place, 0, &mut data)?;
            data.truncate(size as usize);
            Some(data)
        }
        Some(list) => Some(list.value().ok_or_else(broken)?.to_vec()),
    };
    if let Some(list) = list {
        let mut pieces = Vec::new();
        let mut at = 0;
        while let (Some(kind), Some(len)) = (u32_at(&list, at), u16_at(&list, at + 4)) {
            if len == 0 {
                break;
            }
            if kind == DATA && list.get(at + 6) == Some(&0) {
                let vcn = u64_at(&list, at + 8).ok_or_else(broken)?;
                let record = u64_at(&list, at + 16).ok_or_else(broken)? & REF_MASK;
                if record != 0 {
                    pieces.push((vcn, record));
                }
            }
            at += len as usize;
        }
        pieces.sort_unstable();
        for (vcn, record) in pieces {
            read_runs(vol, &runs, record * g.record as u64, &mut rec)?;
            fixup(&mut rec).ok_or_else(broken)?;
            let piece = attributes(&rec)
                .find(|a| is_data(a) && a.first_cluster() == Some(vcn))
                .ok_or_else(broken)?;
            runs.extend(decode_runs(&piece, g.cluster).ok_or_else(broken)?);
        }
    }
    Ok(runs)
}

// ---- Turning records into tree entries ----

struct Link {
    record: u32,
    parent: u32,
    name_off: u32,
    name_len: u16,
}

/// What one record says about a file. Big files spread over several records.
struct Piece {
    record: u32,
    is_base: bool,
    is_dir: bool,
    size: u64,
    alloc: u64,
    mtime: u64,
}

#[derive(Default)]
struct Parsed {
    pieces: Vec<Piece>,
    links: Vec<Link>,
    names: Vec<u8>,
    damaged: u64,
}

fn parse_record(rec: &mut [u8], number: u32, out: &mut Parsed) {
    if !rec.starts_with(b"FILE") {
        return;
    }
    let flags = u16_at(rec, 0x16).unwrap_or(0);
    if flags & 1 == 0 {
        return; // deleted
    }
    if fixup(rec).is_none() {
        out.damaged += 1;
        return;
    }
    let base = u64_at(rec, 0x20).unwrap_or(0) & REF_MASK;
    let record = if base == 0 { number } else { base as u32 };
    let mut piece =
        Piece { record, is_base: base == 0, is_dir: flags & 2 != 0, size: 0, alloc: 0, mtime: 0 };
    for a in attributes(rec) {
        match a.kind {
            STANDARD_INFORMATION if !a.non_resident() => {
                piece.mtime = a.value().and_then(|v| u64_at(v, 8)).unwrap_or(0);
            }
            FILE_NAME if !a.non_resident() => {
                let Some(v) = a.value() else { continue };
                let (Some(parent), Some(&len), Some(&space)) = (u64_at(v, 0), v.get(0x40), v.get(0x41))
                else {
                    continue;
                };
                const DOS_ONLY: u8 = 2;
                let Some(name) = v.get(0x42..0x42 + len as usize * 2) else { continue };
                if space == DOS_ONLY {
                    continue;
                }
                let name = name.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c));
                let start = out.names.len();
                let mut utf8 = [0; 4];
                for c in char::decode_utf16(name) {
                    let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
                    out.names.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
                }
                out.links.push(Link {
                    record,
                    parent: (parent & REF_MASK) as u32,
                    name_off: start as u32,
                    name_len: (out.names.len() - start) as u16,
                });
            }
            // $BadClus has a stream that pretends to span the whole volume.
            DATA if record != BAD_CLUSTERS_RECORD => {
                let Some((size, alloc)) = a.sizes() else { continue };
                // Alternate streams use disk space but are not part of the visible size.
                if !a.is_named() {
                    piece.size += size;
                }
                piece.alloc += alloc;
            }
            _ => {}
        }
    }
    out.pieces.push(piece);
}

fn read_table(
    vol: &impl Volume,
    g: &Geometry,
    root: &str,
    progress: &Progress,
) -> io::Result<(Tree, u64)> {
    if g.record < SECTOR || !g.record.is_power_of_two() || g.cluster == 0 {
        return Err(bad("unexpected volume layout"));
    }
    let runs = mft_runs(vol, g)?;
    let total = g.mft_len / g.record as u64;
    if total <= ROOT_RECORD as u64 || total >= NONE as u64 {
        return Err(bad("unexpected MFT size"));
    }
    progress.total.store(total, Relaxed);

    let per_batch = (BATCH / g.record) as u64;
    let read = |first: u64| -> io::Result<Vec<u8>> {
        let count = per_batch.min(total.saturating_sub(first)) as usize;
        let mut buf = vec![0u8; count * g.record];
        read_runs(vol, &runs, first * g.record as u64, &mut buf)?;
        Ok(buf)
    };
    let mut parsed = Vec::new();
    let mut first = 0;
    let mut batch = read(0)?;
    while !batch.is_empty() {
        progress.check()?;
        // Read the next batch from disk while this one is being decoded.
        let (next, parts) = rayon::join(
            || read(first + per_batch),
            || {
                let per_part = 1024;
                batch
                    .par_chunks_mut(per_part * g.record)
                    .enumerate()
                    .map(|(p, part)| {
                        let mut out = Parsed::default();
                        for (i, rec) in part.chunks_exact_mut(g.record).enumerate() {
                            parse_record(rec, (first as usize + p * per_part + i) as u32, &mut out);
                        }
                        out
                    })
                    .collect::<Vec<_>>()
            },
        );
        for p in &parts {
            progress.items.fetch_add(p.links.len() as u64, Relaxed);
            progress.bytes.fetch_add(p.pieces.iter().map(|p| p.alloc).sum(), Relaxed);
        }
        parsed.extend(parts);
        first += per_batch;
        progress.done.store(first.min(total), Relaxed);
        batch = next?;
    }
    assemble(parsed, total as usize, root)
}

fn assemble(parsed: Vec<Parsed>, total: usize, root: &str) -> io::Result<(Tree, u64)> {
    #[derive(Clone, Default)]
    struct Info {
        size: u64,
        alloc: u64,
        mtime: u64,
        in_use: bool,
        is_dir: bool,
        counted: bool,
    }
    let mut infos = vec![Info::default(); total];
    let mut damaged = 0;
    for p in &parsed {
        damaged += p.damaged;
        for piece in &p.pieces {
            let Some(i) = infos.get_mut(piece.record as usize) else { continue };
            i.size += piece.size;
            i.alloc += piece.alloc;
            if piece.is_base {
                i.in_use = true;
                i.is_dir = piece.is_dir;
                i.mtime = piece.mtime;
            }
        }
    }

    let mut entry_of = vec![NONE; total];
    let mut names = Vec::with_capacity(parsed.iter().map(|p| p.names.len()).sum());
    let mut entries = Vec::with_capacity(parsed.iter().map(|p| p.links.len()).sum());
    for p in &parsed {
        for l in &p.links {
            let Some(info) = infos.get_mut(l.record as usize).filter(|i| i.in_use) else { continue };
            let start = l.name_off as usize;
            let name = std::str::from_utf8(&p.names[start..start + l.name_len as usize]).unwrap_or("?");
            let (name_off, name_len) = push_name(&mut names, name);
            let mut e = Entry {
                name_off,
                name_len,
                flags: if info.is_dir { DIR } else { 0 },
                parent: l.parent, // still a record number; translated below
                size: info.size,
                alloc: info.alloc,
                mtime: info.mtime,
            };
            if info.counted {
                e.flags |= HARDLINK;
                e.size = 0;
                e.alloc = 0;
            } else {
                info.counted = true;
                entry_of[l.record as usize] = entries.len() as u32;
            }
            entries.push(e);
        }
    }
    let root_entry = entry_of[ROOT_RECORD as usize];
    if root_entry == NONE {
        return Err(bad("the root folder is missing from the MFT"));
    }
    for e in &mut entries {
        let parent = e.parent as usize;
        e.parent = match infos.get(parent) {
            Some(i) if i.is_dir => entry_of[parent],
            _ => NONE,
        };
    }
    Ok((Tree::build(names, entries, root_entry, root.to_string()), damaged))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    impl Volume for Vec<u8> {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
            let o = offset as usize;
            assert!(o.is_multiple_of(SECTOR) && buf.len().is_multiple_of(SECTOR), "unaligned volume read");
            buf.copy_from_slice(self.get(o..o + buf.len()).ok_or(io::ErrorKind::UnexpectedEof)?);
            Ok(())
        }
    }

    const CLUSTER: usize = 4096;
    const RECORD: usize = 1024;

    fn attr(kind: u32, body: Vec<u8>) -> Vec<u8> {
        let mut a = body;
        a.resize(a.len().next_multiple_of(8), 0);
        let len = a.len() as u32;
        a[..4].copy_from_slice(&kind.to_le_bytes());
        a[4..8].copy_from_slice(&len.to_le_bytes());
        a
    }
    fn resident(kind: u32, value: &[u8]) -> Vec<u8> {
        let mut a = vec![0u8; 0x18];
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14] = 0x18;
        a.extend_from_slice(value);
        attr(kind, a)
    }
    fn file_name(parent: u64, name: &str, space: u8) -> Vec<u8> {
        let mut v = vec![0u8; 0x42];
        // Real references carry a sequence number in the top 16 bits.
        v[..8].copy_from_slice(&(parent | 7 << 48).to_le_bytes());
        v[0x40] = name.encode_utf16().count() as u8;
        v[0x41] = space;
        v.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        resident(FILE_NAME, &v)
    }
    fn data(vcn: u64, alloc: u64, size: u64, sparse: Option<u64>, named: bool, runs: &[u8]) -> Vec<u8> {
        let mut a = vec![0u8; 0x48];
        a[8] = 1;
        a[9] = named as u8;
        a[0x10..0x18].copy_from_slice(&vcn.to_le_bytes());
        a[0x20] = 0x48;
        a[0x28..0x30].copy_from_slice(&alloc.to_le_bytes());
        a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
        if let Some(used) = sparse {
            a[0x0C..0x0E].copy_from_slice(&0x8000u16.to_le_bytes());
            a[0x40..0x48].copy_from_slice(&used.to_le_bytes());
        }
        a.extend_from_slice(runs);
        a.push(0);
        attr(DATA, a)
    }
    fn record(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; 0x38];
        r[..4].copy_from_slice(b"FILE");
        r[4] = 0x30;
        r[6] = 3;
        r[0x14] = 0x38;
        r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        r[0x20..0x28].copy_from_slice(&base.to_le_bytes());
        for a in attrs {
            r.extend_from_slice(a);
        }
        r.extend_from_slice(&[0xFF; 4]);
        assert!(r.len() <= RECORD - 2);
        r.resize(RECORD, 0);
        // Protect the sectors the way NTFS does.
        r[0x30..0x32].copy_from_slice(&[0xAB, 0xCD]);
        for i in 1..3 {
            let end = i * SECTOR;
            let (a, b) = (r[end - 2], r[end - 1]);
            r[0x30 + i * 2] = a;
            r[0x31 + i * 2] = b;
            r[end - 2..end].copy_from_slice(&[0xAB, 0xCD]);
        }
        r
    }

    /// A tiny volume whose MFT is split: clusters 2-3, then cluster 8, described by record 7.
    fn volume() -> (Vec<u8>, Geometry) {
        let mut list = vec![0u8; 64];
        for (i, (vcn, rec)) in [(0u64, 0u64), (2, 7)].into_iter().enumerate() {
            let e = &mut list[i * 32..];
            e[..4].copy_from_slice(&DATA.to_le_bytes());
            e[4] = 32;
            e[8..16].copy_from_slice(&vcn.to_le_bytes());
            e[16..24].copy_from_slice(&(rec | 1 << 48).to_le_bytes());
        }
        let mut stamp = vec![0u8; 0x30];
        stamp[8..16].copy_from_slice(&12345u64.to_le_bytes());
        let empty = || vec![0u8; RECORD];
        let long_name = "ö".repeat(200);
        let recs = [
            record(1, 0, &[
                resident(ATTRIBUTE_LIST, &list),
                file_name(5, "$MFT", 3),
                data(0, 12288, 12288, None, false, &[0x11, 2, 2]),
            ]),
            empty(),
            empty(),
            empty(),
            empty(),
            record(3, 0, &[file_name(5, ".", 3)]),
            record(3, 0, &[file_name(5, "docs", 3)]),
            record(1, 1 << 48, &[]), // replaced below
            // $BadClus: must not count as volume-sized
            record(1, 0, &[file_name(5, "$BadClus", 3), data(0, 1 << 40, 1 << 40, None, true, &[])]),
            // hard linked file with a DOS alias and an alternate stream
            record(1, 0, &[
                resident(STANDARD_INFORMATION, &stamp),
                file_name(6, "LONGNA~1.TXT", 2),
                file_name(6, "long name.txt", 1),
                file_name(5, "other.txt", 0),
                data(0, 8192, 5000, None, false, &[0x11, 2, 20]),
                data(0, 4096, 100, None, true, &[0x11, 1, 30]),
            ]),
            // file whose sizes live in an extension record (11)
            record(1, 0, &[file_name(6, &long_name, 1)]),
            record(1, 10 | 1 << 48, &[data(0, 1 << 20, 1 << 20, Some(65536), false, &[0x11, 16, 40])]),
        ];
        let mut recs = recs.to_vec();
        recs[7] = record(1, 0, &[data(2, 0, 0, None, false, &[0x11, 1, 8])]);
        let deleted = record(0, 0, &[file_name(5, "deleted", 3)]);
        recs[1] = deleted;
        let mut torn = record(1, 0, &[file_name(5, "torn", 3)]);
        torn[RECORD - 1] ^= 1;
        recs[2] = torn;
        recs[3] = record(1, 0, &[file_name(5, "tiny.ini", 3), resident(DATA, b"hello")]);

        let mut vol = vec![0u8; CLUSTER * 16];
        for (i, r) in recs.iter().enumerate() {
            let at = if i < 8 { CLUSTER * 2 + i * RECORD } else { CLUSTER * 8 + (i - 8) * RECORD };
            vol[at..at + RECORD].copy_from_slice(r);
        }
        let g = Geometry {
            cluster: CLUSTER as u64,
            record: RECORD,
            mft_start: 2 * CLUSTER as u64,
            mft_len: 12 * RECORD as u64,
        };
        (vol, g)
    }

    #[test]
    fn reads_fragmented_table() {
        let (vol, g) = volume();
        let (t, damaged) = read_table(&vol, &g, "X:\\", &Progress::default()).unwrap();
        assert_eq!(damaged, 1);
        let mut found: Vec<_> = t
            .descendants(t.root)
            .into_iter()
            .map(|i| (t.path(i), t.node(i).size, t.node(i).alloc))
            .collect();
        found.sort();
        let long = format!("X:\\docs\\{}", "ö".repeat(200));
        let want = [
            ("X:\\", 5005 + 12288 + (1 << 20), 12288 + 12288 + 65536),
            ("X:\\$BadClus", 0, 0),
            ("X:\\$MFT", 12288, 12288),
            ("X:\\docs", 5000 + (1 << 20), 12288 + 65536),
            ("X:\\docs\\long name.txt", 5000, 12288),
            (long.as_str(), 1 << 20, 65536),
            ("X:\\other.txt", 0, 0),
            ("X:\\tiny.ini", 5, 0),
        ];
        let want: Vec<_> = want.iter().map(|&(p, s, a)| (p.to_string(), s, a)).collect();
        assert_eq!(found, want);
        let f = t.descendants(t.root).into_iter().find(|&i| t.name(i) == "long name.txt").unwrap();
        assert_eq!(t.node(f).mtime, 12345);
    }

    #[test]
    fn decodes_runs() {
        // 0x1000 clusters at 0x20, a sparse gap of 5, then 2 clusters 16 before the first run
        let a = data(0, 0, 0, None, false, &[0x12, 0x00, 0x10, 0x20, 0x01, 5, 0x11, 2, 0xF0]);
        let runs = decode_runs(&Attr { kind: DATA, raw: &a }, 1).unwrap();
        assert_eq!(runs, [(0x1000, Some(0x20)), (5, None), (2, Some(0x10))]);
    }

    #[test]
    fn survives_garbage() {
        let (vol, g) = volume();
        let mut seed = 1u32;
        for _ in 0..3000 {
            let mut v = vol.clone();
            for _ in 0..20 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let at = CLUSTER * 2 + seed as usize % (CLUSTER * 7);
                v[at] = (seed >> 24) as u8;
            }
            let _ = read_table(&v, &g, "X:\\", &Progress::default());
        }
    }

    #[test]
    fn can_be_cancelled() {
        let (vol, g) = volume();
        let p = Progress { cancel: AtomicBool::new(true), ..Default::default() };
        let e = read_table(&vol, &g, "X:\\", &p).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    }
}
