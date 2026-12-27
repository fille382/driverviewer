//! The in-memory file tree shared by the scanners and the GUI.

use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::io::{self, Write};

pub const NONE: u32 = u32::MAX;

pub const DIR: u8 = 1;
/// An additional name of a file whose size is already counted elsewhere.
pub const HARDLINK: u8 = 2;
/// A junction, symlink or mount point (never followed).
pub const LINK: u8 = 4;
pub const REMOVED: u8 = 8;

/// One file or folder as reported by a scanner.
pub struct Entry {
    pub name_off: u32,
    pub name_len: u16,
    pub flags: u8,
    /// Index of the parent entry, or `NONE` if it has none.
    pub parent: u32,
    pub size: u64,
    pub alloc: u64,
    pub mtime: u64,
}

pub struct Node {
    name_off: u32,
    name_len: u16,
    pub flags: u8,
    pub ext: u32,
    pub parent: u32,
    first_child: u32,
    child_count: u32,
    pub size: u64,
    pub alloc: u64,
    pub mtime: u64,
    pub files: u32,
    pub dirs: u32,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.flags & DIR != 0
    }
    pub fn is_removed(&self) -> bool {
        self.flags & REMOVED != 0
    }
}

pub struct ExtStat {
    pub name: String,
    pub files: u64,
    pub size: u64,
    pub alloc: u64,
}

pub struct Tree {
    names: Vec<u8>,
    pub nodes: Vec<Node>,
    children: Vec<u32>,
    pub root: u32,
    pub root_path: String,
    /// Indexed by `Node::ext`.
    pub exts: Vec<ExtStat>,
}

/// Appends a name to the shared name buffer and returns its location.
pub fn push_name(names: &mut Vec<u8>, name: &str) -> (u32, u16) {
    let off = u32::try_from(names.len()).expect("more than 4 GiB of file names");
    names.extend_from_slice(name.as_bytes());
    (off, name.len() as u16)
}

impl Tree {
    pub fn build(names: Vec<u8>, entries: Vec<Entry>, root: u32, root_path: String) -> Tree {
        let mut nodes: Vec<Node> = entries
            .into_iter()
            .map(|e| Node {
                name_off: e.name_off,
                name_len: e.name_len,
                flags: e.flags,
                ext: NONE,
                parent: e.parent,
                first_child: 0,
                child_count: 0,
                size: e.size,
                alloc: e.alloc,
                mtime: e.mtime,
                files: 0,
                dirs: 0,
            })
            .collect();
        nodes[root as usize].parent = NONE;

        // Lay the children of every node out contiguously, in node order.
        for i in 0..nodes.len() {
            let p = nodes[i].parent;
            if p != NONE {
                nodes[p as usize].child_count += 1;
            }
        }
        let mut next = 0u32;
        let mut cursor = Vec::with_capacity(nodes.len());
        for n in &mut nodes {
            n.first_child = next;
            cursor.push(next);
            next += n.child_count;
        }
        let mut children = vec![0u32; next as usize];
        for (i, n) in nodes.iter().enumerate() {
            if n.parent != NONE {
                let c = &mut cursor[n.parent as usize];
                children[*c as usize] = i as u32;
                *c += 1;
            }
        }

        // Breadth-first order from the root; anything unreachable is ignored.
        let mut order = vec![root];
        let mut at = 0;
        while at < order.len() {
            let n = &nodes[order[at] as usize];
            let (a, b) = (n.first_child as usize, (n.first_child + n.child_count) as usize);
            order.extend_from_slice(&children[a..b]);
            at += 1;
        }

        let mut tree = Tree { names, nodes, children, root, root_path, exts: Vec::new() };
        tree.classify(&order);

        for &i in order.iter().skip(1).rev() {
            let n = &tree.nodes[i as usize];
            let (parent, size, alloc, mut files, mut dirs) = (n.parent, n.size, n.alloc, n.files, n.dirs);
            if n.is_dir() {
                dirs += 1;
            } else {
                files += 1;
            }
            let p = &mut tree.nodes[parent as usize];
            p.size += size;
            p.alloc += alloc;
            p.files += files;
            p.dirs += dirs;
        }

        // Biggest first, sorting every folder's slice in parallel.
        let nodes = &tree.nodes;
        let mut slices = Vec::new();
        let mut rest = tree.children.as_mut_slice();
        for n in nodes {
            let (head, tail) = rest.split_at_mut(n.child_count as usize);
            if head.len() > 1 {
                slices.push(head);
            }
            rest = tail;
        }
        slices.par_iter_mut().for_each(|s| sort_by_alloc(nodes, s));
        tree
    }

    fn classify(&mut self, order: &[u32]) {
        let mut ids: HashMap<String, u32> = HashMap::new();
        for &i in order {
            if self.nodes[i as usize].is_dir() {
                continue;
            }
            let ext = extension(self.name(i)).to_lowercase();
            let id = match ids.get(&ext) {
                Some(&id) => id,
                None => {
                    let id = self.exts.len() as u32;
                    self.exts.push(ExtStat { name: ext.clone(), files: 0, size: 0, alloc: 0 });
                    ids.insert(ext, id);
                    id
                }
            };
            let n = &mut self.nodes[i as usize];
            n.ext = id;
            let s = &mut self.exts[id as usize];
            s.files += 1;
            s.size += n.size;
            s.alloc += n.alloc;
        }
    }

    pub fn node(&self, i: u32) -> &Node {
        &self.nodes[i as usize]
    }

    pub fn name(&self, i: u32) -> &str {
        if i == self.root {
            return &self.root_path;
        }
        let n = &self.nodes[i as usize];
        let start = n.name_off as usize;
        std::str::from_utf8(&self.names[start..start + n.name_len as usize]).unwrap_or("?")
    }

    fn all_children(&self, i: u32) -> &[u32] {
        let n = &self.nodes[i as usize];
        &self.children[n.first_child as usize..(n.first_child + n.child_count) as usize]
    }

    /// Children that still exist, largest first.
    pub fn children(&self, i: u32) -> impl Iterator<Item = u32> + '_ {
        self.all_children(i).iter().copied().filter(|&c| !self.node(c).is_removed())
    }

    pub fn has_children(&self, i: u32) -> bool {
        self.children(i).next().is_some()
    }

    pub fn path(&self, i: u32) -> String {
        let mut parts = Vec::new();
        let mut at = i;
        while at != self.root && at != NONE {
            parts.push(self.name(at));
            at = self.node(at).parent;
        }
        let mut path = self.root_path.clone();
        for part in parts.iter().rev() {
            if !path.ends_with('\\') {
                path.push('\\');
            }
            path.push_str(part);
        }
        path
    }

    /// Every reachable node, parents before children.
    pub fn descendants(&self, from: u32) -> Vec<u32> {
        let mut order = vec![from];
        let mut at = 0;
        while at < order.len() {
            order.extend(self.children(order[at]));
            at += 1;
        }
        order
    }

    /// All files, largest first.
    pub fn files_by_size(&self) -> Vec<u32> {
        let mut files = self.descendants(self.root);
        files.retain(|&i| !self.node(i).is_dir());
        sort_by_alloc(&self.nodes, &mut files);
        files
    }

    /// Takes a deleted file or folder out of all totals.
    pub fn remove(&mut self, i: u32) {
        if i == self.root || self.node(i).is_removed() {
            return;
        }
        for d in self.descendants(i) {
            let n = &mut self.nodes[d as usize];
            n.flags |= REMOVED;
            if !n.is_dir() {
                let s = &mut self.exts[n.ext as usize];
                s.files -= 1;
                s.size -= n.size;
                s.alloc -= n.alloc;
            }
        }
        let n = self.node(i);
        let own = n.is_dir() as u32;
        let (size, alloc, files, dirs) = (n.size, n.alloc, n.files + 1 - own, n.dirs + own);
        let mut p = n.parent;
        while p != NONE {
            let n = &mut self.nodes[p as usize];
            n.size -= size;
            n.alloc -= alloc;
            n.files -= files;
            n.dirs -= dirs;
            let (a, b) = (n.first_child as usize, (n.first_child + n.child_count) as usize);
            p = n.parent;
            sort_by_alloc(&self.nodes, &mut self.children[a..b]);
        }
    }

    pub fn write_csv(&self, out: impl Write) -> io::Result<()> {
        let mut out = io::BufWriter::with_capacity(1 << 20, out);
        // The byte order mark makes Excel read the file as UTF-8.
        out.write_all(b"\xEF\xBB\xBFPath,Type,Size,Allocated,Files,Folders,Modified\r\n")?;
        for i in self.descendants(self.root) {
            let n = self.node(i);
            writeln!(
                out,
                "\"{}\",{},{},{},{},{},{}\r",
                self.path(i).replace('"', "\"\""),
                if n.is_dir() { "Folder" } else { "File" },
                n.size,
                n.alloc,
                n.files,
                n.dirs,
                crate::win::format_time(n.mtime)
            )?;
        }
        out.flush()
    }
}

fn sort_by_alloc(nodes: &[Node], items: &mut [u32]) {
    items.par_sort_unstable_by_key(|&c| {
        let n = &nodes[c as usize];
        (Reverse(n.alloc), Reverse(n.size), c)
    });
}

/// The part after the last dot, or "" when there is no usable extension.
pub fn extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(p) if p > 0 && name.len() - p <= 16 => &name[p + 1..],
        _ => "",
    }
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1023.95 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Tree {
        let mut names = Vec::new();
        let mut entries = Vec::new();
        for (name, parent, flags, size, alloc) in [
            ("", NONE, DIR, 0, 0),
            ("a", 0, DIR, 0, 0),
            ("small.TXT", 1, 0, 10, 4096),
            ("big.bin", 1, 0, 9000, 12288),
            ("top.txt", 0, 0, 5, 8192),
            ("orphan", NONE, 0, 99, 99),
        ] {
            let (name_off, name_len) = push_name(&mut names, name);
            entries.push(Entry { name_off, name_len, flags, parent, size, alloc, mtime: 0 });
        }
        Tree::build(names, entries, 0, "X:\\".into())
    }

    #[test]
    fn totals_order_and_paths() {
        let t = sample();
        let r = t.node(0);
        assert_eq!((r.size, r.alloc, r.files, r.dirs), (9015, 24576, 3, 1));
        assert_eq!(t.children(0).collect::<Vec<_>>(), [1, 4]);
        assert_eq!(t.children(1).collect::<Vec<_>>(), [3, 2]);
        assert_eq!(t.path(2), "X:\\a\\small.TXT");
        assert_eq!(t.files_by_size(), [3, 4, 2]);
        let txt = t.exts.iter().find(|e| e.name == "txt").unwrap();
        assert_eq!((txt.files, txt.alloc), (2, 12288));
    }

    #[test]
    fn removing_updates_ancestors() {
        let mut t = sample();
        t.remove(3);
        assert_eq!((t.node(1).alloc, t.node(0).alloc, t.node(0).files), (4096, 12288, 2));
        assert_eq!(t.children(0).collect::<Vec<_>>(), [4, 1]);
        t.remove(1);
        t.remove(1);
        let r = t.node(0);
        assert_eq!((r.size, r.alloc, r.files, r.dirs), (5, 8192, 1, 0));
    }

    #[test]
    fn formatting() {
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(human(1024 * 1024 - 1), "1.0 MB");
        assert_eq!(thousands(1234567), "1 234 567");
        assert_eq!(extension("a.tar.gz"), "gz");
        assert_eq!(extension(".gitignore"), "");
    }

    #[test]
    fn csv_quotes_paths() {
        let mut buf = Vec::new();
        sample().write_csv(&mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert_eq!(s.lines().count(), 6);
        assert!(s.contains("\"X:\\a\\big.bin\",File,9000,12288,0,0,"));
    }
}
