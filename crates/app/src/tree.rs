// SPDX-License-Identifier: GPL-3.0-or-later
//! The contents of a snapshot arranged as a tree, for the Restore tab. Kept
//! small: a snapshot can hold hundreds of thousands of files.

// Off macOS only the tests use this module.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use ibindle_core::repo::SnapEntry;

/// A sorted list of entries; children are indexes into it.
#[derive(Default)]
pub struct Tree {
    /// Sorted by path. Folder sizes are the sums of their contents.
    entries: Vec<SnapEntry>,
    /// (first, count) into `order` for each entry, and for the top at the end.
    children: Vec<(u32, u32)>,
    /// Entry indexes grouped by parent, each group in display order.
    order: Vec<u32>,
}

impl Tree {
    pub fn build(mut entries: Vec<SnapEntry>) -> Tree {
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        entries.dedup_by(|a, b| a.path == b.path);
        let n = entries.len();
        let find = |entries: &[SnapEntry], path: &str| {
            entries
                .binary_search_by(|e| e.path.as_str().cmp(path))
                .unwrap_or(n)
        };
        let parents: Vec<u32> = entries
            .iter()
            .map(|e| {
                let parent = e.path.rsplit_once('/').map_or("", |(p, _)| p);
                (if parent.is_empty() {
                    n
                } else {
                    find(&entries, parent)
                }) as u32
            })
            .collect();
        for e in &mut entries {
            if e.is_dir {
                e.size = 0;
            }
        }
        // A folder sorts before everything inside it, so going backwards every
        // entry is complete before it is added to its parent.
        for i in (0..n).rev() {
            let (p, size) = (parents[i] as usize, entries[i].size);
            if p < n {
                entries[p].size += size;
            }
        }
        // Folders first, then by name, ignoring case.
        let mut order: Vec<u32> = (0..n as u32).collect();
        order.sort_by_cached_key(|&i| {
            let e = &entries[i as usize];
            (
                parents[i as usize],
                !e.is_dir,
                name_of(&e.path).to_lowercase(),
            )
        });
        let mut children = vec![(0, 0); n + 1];
        for (at, &i) in order.iter().enumerate() {
            let c = &mut children[parents[i as usize] as usize];
            if c.1 == 0 {
                c.0 = at as u32;
            }
            c.1 += 1;
        }
        Tree {
            entries,
            children,
            order,
        }
    }

    fn index(&self, path: &str) -> Option<usize> {
        if path.is_empty() {
            return Some(self.entries.len());
        }
        self.entries
            .binary_search_by(|e| e.path.as_str().cmp(path))
            .ok()
    }

    pub fn get(&self, path: &str) -> Option<&SnapEntry> {
        self.entries.get(self.index(path)?)
    }

    pub fn is_dir(&self, path: &str) -> bool {
        self.get(path).is_some_and(|e| e.is_dir)
    }

    /// How many items the folder has ("" = the top).
    pub fn child_count(&self, path: &str) -> usize {
        self.index(path)
            .and_then(|i| self.children.get(i))
            .map_or(0, |c| c.1 as usize)
    }

    /// The path of the folder's `n`-th item.
    pub fn child(&self, path: &str, n: usize) -> Option<&str> {
        let &(first, count) = self.children.get(self.index(path)?)?;
        if n >= count as usize {
            return None;
        }
        let i = *self.order.get(first as usize + n)?;
        Some(&self.entries[i as usize].path)
    }

    /// Files and their total size.
    pub fn total(&self) -> (u64, u64) {
        self.entries
            .iter()
            .filter(|e| !e.is_dir)
            .fold((0, 0), |(n, b), e| (n + 1, b + e.size))
    }
}

pub fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_first_with_sizes() {
        let e = |path: &str, is_dir, size| SnapEntry {
            path: path.into(),
            is_dir,
            size,
            mtime: None,
        };
        let t = Tree::build(vec![
            e("b.txt", false, 1),
            e("Папка", true, 96),
            e("Папка/x", true, 0),
            e("Папка/x/big", false, 10),
            e("Папка/a-b", false, 5),
            e("Папка-2", true, 0),
            e("A.txt", false, 2),
        ]);
        let kids = |p: &str| -> Vec<&str> {
            (0..t.child_count(p))
                .map(|i| t.child(p, i).unwrap())
                .collect()
        };
        assert_eq!(kids(""), ["Папка", "Папка-2", "A.txt", "b.txt"]);
        assert_eq!(kids("Папка"), ["Папка/x", "Папка/a-b"]);
        assert_eq!(kids("Папка-2"), [""; 0]);
        assert_eq!(t.get("Папка").unwrap().size, 15);
        assert_eq!(t.total(), (4, 18));
        assert_eq!(t.child("", 9), None);
        assert_eq!(Tree::default().child_count(""), 0);
    }
}
