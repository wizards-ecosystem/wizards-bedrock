use std::collections::BTreeMap;

use anyhow::{Context, Result};

#[derive(Clone, Debug)]
pub(crate) enum Node {
    Directory,
    File(Vec<u8>),
    Symlink(String),
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) mode: u16,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) node: Node,
}

impl Entry {
    fn owned_by_root(mode: u16, node: Node) -> Self {
        Self {
            mode,
            uid: 0,
            gid: 0,
            node,
        }
    }

    pub(crate) fn unix_mode(&self) -> u32 {
        let kind = match self.node {
            Node::Directory => 0o040_000,
            Node::File(_) => 0o100_000,
            Node::Symlink(_) => 0o120_000,
        };
        kind | u32::from(self.mode)
    }
}

// Paths have no leading slash and "" is the root, so a parent always sorts before its children.
#[derive(Debug)]
pub(crate) struct Tree(BTreeMap<String, Entry>);

impl Tree {
    pub(crate) fn new() -> Self {
        let mut tree = Self(BTreeMap::new());
        tree.directory("");
        tree
    }

    pub(crate) fn entries(&self) -> &BTreeMap<String, Entry> {
        &self.0
    }

    pub(crate) fn insert(&mut self, path: &str, entry: Entry) {
        if let Some((parent, _)) = path.rsplit_once('/')
            && !self.0.contains_key(parent)
        {
            self.directory(parent);
        }
        self.0.insert(path.to_owned(), entry);
    }

    pub(crate) fn directory(&mut self, path: &str) {
        self.insert(path, Entry::owned_by_root(0o755, Node::Directory));
    }

    pub(crate) fn file(&mut self, path: &str, mode: u16, bytes: impl Into<Vec<u8>>) {
        self.insert(path, Entry::owned_by_root(mode, Node::File(bytes.into())));
    }

    pub(crate) fn symlink(&mut self, path: &str, target: &str) {
        let node = Node::Symlink(target.to_owned());
        self.insert(path, Entry::owned_by_root(0o777, node));
    }

    pub(crate) fn copy_from(&mut self, other: &Self, path: &str) -> Result<()> {
        let entry = other
            .0
            .get(path)
            .with_context(|| format!("the userland has no /{path}"))?;
        self.insert(path, entry.clone());
        Ok(())
    }
}
