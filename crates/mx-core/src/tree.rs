//! Folder tree over a flat entry list (for browsing archives in the GUI).
//! Folders that are only implied by member paths are synthesized.

use std::collections::HashMap;

use crate::entry::{Entry, EntryKind, Timestamp};

pub type NodeId = u32;
pub const ROOT: NodeId = 0;

#[derive(Clone, Debug)]
pub struct Node {
    pub name: String,
    pub parent: NodeId,
    pub children: Vec<NodeId>,
    /// Index into the entry list, when the node corresponds to a real member.
    pub entry: Option<usize>,
    pub is_dir: bool,
    /// Uncompressed size (sum of descendants for folders).
    pub size: u64,
    /// Compressed size where known (sum of descendants for folders).
    pub packed: u64,
    pub mtime: Option<Timestamp>,
    /// Number of files below a folder.
    pub files: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Tree {
    pub nodes: Vec<Node>,
}

impl Tree {
    pub fn build(entries: &[Entry]) -> Tree {
        let mut nodes = vec![Node {
            name: String::new(),
            parent: ROOT,
            children: Vec::new(),
            entry: None,
            is_dir: true,
            size: 0,
            packed: 0,
            mtime: None,
            files: 0,
        }];
        let mut index: HashMap<(NodeId, String), NodeId> = HashMap::with_capacity(entries.len() * 2);

        for (i, e) in entries.iter().enumerate() {
            if e.path.is_empty() {
                continue;
            }
            let mut parent = ROOT;
            let comps: Vec<&str> = e.path.split('/').collect();
            for (depth, comp) in comps.iter().enumerate() {
                let last = depth + 1 == comps.len();
                let key = (parent, comp.to_string());
                let id = match index.get(&key) {
                    Some(&id) => id,
                    None => {
                        let id = nodes.len() as NodeId;
                        nodes.push(Node {
                            name: comp.to_string(),
                            parent,
                            children: Vec::new(),
                            entry: None,
                            is_dir: !last || e.kind == EntryKind::Dir,
                            size: 0,
                            packed: 0,
                            mtime: None,
                            files: 0,
                        });
                        nodes[parent as usize].children.push(id);
                        index.insert(key, id);
                        id
                    }
                };
                if last {
                    let n = &mut nodes[id as usize];
                    // Duplicate names: the later member wins (like extraction would).
                    n.entry = Some(i);
                    n.is_dir = e.kind == EntryKind::Dir || !n.children.is_empty();
                    n.mtime = e.mtime;
                    if !n.is_dir {
                        n.size = e.size;
                        n.packed = e.packed.unwrap_or(0);
                        n.files = 1;
                    }
                }
                parent = id;
            }
        }

        // Children are always created after their parents, so a reverse sweep aggregates.
        for id in (1..nodes.len()).rev() {
            let (size, packed, files, mtime, parent) = {
                let n = &nodes[id];
                (n.size, n.packed, n.files, n.mtime, n.parent as usize)
            };
            let p = &mut nodes[parent];
            p.size += size;
            p.packed += packed;
            p.files += files;
            if p.entry.is_none() && mtime > p.mtime {
                p.mtime = mtime;
            }
        }
        Tree { nodes }
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id as usize]
    }

    /// Archive path of a node ("" for the root).
    pub fn path_of(&self, mut id: NodeId) -> String {
        let mut parts = Vec::new();
        while id != ROOT {
            let n = &self.nodes[id as usize];
            parts.push(n.name.as_str());
            id = n.parent;
        }
        parts.reverse();
        parts.join("/")
    }

    pub fn find(&self, path: &str) -> Option<NodeId> {
        let mut id = ROOT;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            id = *self.nodes[id as usize]
                .children
                .iter()
                .find(|&&c| self.nodes[c as usize].name == comp)?;
        }
        Some(id)
    }

    /// Every entry index at or below `id`.
    pub fn collect_entries(&self, id: NodeId, out: &mut Vec<usize>) {
        let mut stack = vec![id];
        while let Some(n) = stack.pop() {
            let node = &self.nodes[n as usize];
            if let Some(e) = node.entry {
                out.push(e);
            }
            stack.extend(node.children.iter().copied());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_implicit_dirs() {
        let mut a = Entry::new("a/b/c.txt".into(), EntryKind::File);
        a.size = 10;
        let mut d = Entry::new("a/d.txt".into(), EntryKind::File);
        d.size = 5;
        let t = Tree::build(&[a, d]);
        let a_id = t.find("a").unwrap();
        assert!(t.node(a_id).is_dir);
        assert_eq!(t.node(a_id).size, 15);
        assert_eq!(t.node(a_id).files, 2);
        assert_eq!(t.path_of(t.find("a/b/c.txt").unwrap()), "a/b/c.txt");
        let mut v = Vec::new();
        t.collect_entries(a_id, &mut v);
        v.sort();
        assert_eq!(v, vec![0, 1]);
    }
}
