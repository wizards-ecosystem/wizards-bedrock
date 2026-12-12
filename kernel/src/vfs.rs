use core::fmt;

use fat32::FatError;
use native_abi::directory as page;
use native_abi::limits::{PATH_BYTES, PATH_DEPTH};
use path_walk::PathError;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Directory {
    Fat { cluster: u32 },
    Tmp { index: usize },
    Dev,
}

impl Directory {
    pub(crate) fn scope(self) -> (u8, u64) {
        match self {
            Self::Fat { cluster } => (1, u64::from(cluster)),
            Self::Tmp { index } => (2, index as u64),
            Self::Dev => (3, 0),
        }
    }
}

pub(crate) struct DirectoryPage {
    pub(crate) bytes: [u8; page::BYTES],
    pub(crate) len: usize,
    pub(crate) next: Option<[u32; 4]>,
}

impl DirectoryPage {
    fn entry(&mut self, name: &[u8], directory: bool) -> bool {
        let end = self.len + 2 + name.len();
        let Some(record) = self.bytes.get_mut(self.len..end) else {
            return false;
        };
        let Ok(length) = u8::try_from(name.len()) else {
            return false;
        };
        record[0] = length;
        record[1] = if directory { page::IS_DIRECTORY } else { 0 };
        record[2..].copy_from_slice(name);
        self.bytes[page::COUNT_AT] += 1;
        self.len = end;
        true
    }

    fn indexed<'a>(&mut self, start: u32, entries: impl Iterator<Item = (&'a [u8], bool)>) {
        for (index, (name, directory)) in entries.enumerate().skip(start as usize) {
            if !self.entry(name, directory) {
                self.next = Some([index as u32, 0, 0, 0]);
                break;
            }
        }
    }
}

pub(crate) fn directory_page(
    directory: Directory,
    cursor: Option<[u32; 4]>,
) -> Result<DirectoryPage, Error> {
    let mut result = DirectoryPage {
        bytes: [0; page::BYTES],
        len: page::ENTRIES_AT,
        next: None,
    };
    let index = cursor.map_or(0, |words| words[0]);
    match directory {
        Directory::Fat { cluster } => {
            let mut volume = crate::fs::mount().ok_or(Error::NoVolume)??;
            let mut cursor = cursor.map_or_else(
                || fat32::DirectoryCursor::new(cluster),
                fat32::DirectoryCursor::resume,
            );
            let chunk = volume.directory_chunk(&mut cursor)?;
            for entry in chunk.entries() {
                assert!(
                    result.entry(entry.name(), entry.is_directory()),
                    "FAT sector exceeds a directory packet"
                );
            }
            result.next = cursor.continuation();
        }
        Directory::Tmp { index: directory } => {
            let listing = crate::tmpfs::list(directory).ok_or(Error::NotFound)?;
            result.indexed(
                index,
                listing
                    .entries()
                    .iter()
                    .map(|entry| (entry.name(), entry.is_directory())),
            );
        }
        Directory::Dev => {
            result.indexed(
                index,
                crate::devfs::DEVICES
                    .into_iter()
                    .map(|device| (device.name(), false)),
            );
        }
    }
    if result.next.is_none() {
        result.bytes[page::FLAGS_AT] = page::END;
    }
    Ok(result)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum File {
    Fat { cluster: u32, size: u32 },
    Tmp { at: usize, len: usize },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Node {
    Directory(Directory),
    File(File),
    Device(crate::devfs::Device),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Error {
    Path(PathError),
    Backend(FatError),
    NoVolume,
    NotADirectory,
    NotFound,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(error) => write!(formatter, "{error}"),
            Self::Backend(error) => write!(formatter, "{error}"),
            Self::NoVolume => formatter.write_str("no volume is mounted"),
            Self::NotADirectory => formatter.write_str("a path component is not a directory"),
            Self::NotFound => formatter.write_str("no such entry"),
        }
    }
}

impl core::error::Error for Error {}

impl From<PathError> for Error {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

impl From<FatError> for Error {
    fn from(error: FatError) -> Self {
        match error {
            FatError::NotFound => Self::NotFound,
            FatError::WrongKind => Self::NotADirectory,
            other => Self::Backend(other),
        }
    }
}

pub(crate) fn root() -> Option<Directory> {
    crate::fs::mount()
        .and_then(Result::ok)
        .map(|volume| Directory::Fat {
            cluster: volume.root_cluster(),
        })
}

pub(crate) const fn tmp_root() -> Directory {
    Directory::Tmp {
        index: crate::tmpfs::ROOT,
    }
}

#[derive(Debug)]
pub(crate) struct Resolve {
    origin: Directory,
    directory: Directory,
    path: [u8; PATH_BYTES],
    lengths: [u8; PATH_DEPTH],
    offset: usize,
    depth: usize,
    index: usize,
    volume: Option<crate::fs::Mounted>,
    cursor: Option<fat32::DirectoryCursor>,
}

impl Resolve {
    pub(crate) fn new(directory: Directory, path: &[u8]) -> Result<Self, Error> {
        let mut components = [b"".as_slice(); PATH_DEPTH];
        let depth = path_walk::split(path, &mut components)?;
        if depth == 0 {
            return Err(Error::Path(PathError::Empty));
        }
        let mut owned = [0; PATH_BYTES];
        let mut lengths = [0; PATH_DEPTH];
        let mut end = 0;
        for (index, name) in components[..depth].iter().enumerate() {
            let start = end;
            end += name.len();
            let Some(destination) = owned.get_mut(start..end) else {
                return Err(Error::Path(PathError::NameTooLong));
            };
            destination.copy_from_slice(name);
            lengths[index] = name.len() as u8;
        }
        Ok(Self {
            origin: directory,
            directory,
            path: owned,
            lengths,
            offset: 0,
            depth,
            index: 0,
            volume: None,
            cursor: None,
        })
    }

    pub(crate) fn step(&mut self) -> Result<Option<Node>, Error> {
        let start = self.offset;
        let end = start + usize::from(self.lengths[self.index]);
        let name = &self.path[start..end];
        let last = self.index + 1 == self.depth;
        let node = match self.directory {
            Directory::Fat { cluster } => {
                let volume = match &mut self.volume {
                    Some(volume) => volume,
                    None => self
                        .volume
                        .insert(crate::fs::mount().ok_or(Error::NoVolume)??),
                };
                let cursor = self
                    .cursor
                    .get_or_insert_with(|| fat32::DirectoryCursor::new(cluster));
                let Some(entry) = volume.lookup_step(cursor, name)? else {
                    return Ok(None);
                };
                if entry.is_directory() {
                    Node::Directory(Directory::Fat {
                        cluster: entry.cluster,
                    })
                } else {
                    Node::File(File::Fat {
                        cluster: entry.cluster,
                        size: entry.size,
                    })
                }
            }
            Directory::Tmp { index } => match crate::tmpfs::lookup(index, name)
                .ok_or(Error::NotFound)?
            {
                crate::tmpfs::Found::Directory(index) => Node::Directory(Directory::Tmp { index }),
                crate::tmpfs::Found::File { at, len } => Node::File(File::Tmp { at, len }),
            },
            Directory::Dev => Node::Device(crate::devfs::lookup(name).ok_or(Error::NotFound)?),
        };
        if last {
            if node == Node::Directory(self.origin) {
                return Err(Error::Path(PathError::Empty));
            }
            return Ok(Some(node));
        }
        let Node::Directory(directory) = node else {
            return Err(Error::NotADirectory);
        };
        self.directory = directory;
        self.offset = end;
        self.index += 1;
        self.cursor = None;
        Ok(None)
    }
}

pub(crate) fn resolve(at: Directory, path: &[u8]) -> Result<Node, Error> {
    let mut resolve = Resolve::new(at, path)?;
    loop {
        if let Some(node) = resolve.step()? {
            return Ok(node);
        }
    }
}

#[derive(Debug)]
pub(crate) enum Read {
    Fat {
        volume: Option<crate::fs::Mounted>,
        cursor: fat32::FileRead,
    },
    Tmp {
        at: usize,
        len: usize,
        offset: usize,
    },
}

impl Read {
    pub(crate) fn new(file: File, offset: u32) -> Self {
        match file {
            File::Fat { cluster, size } => Self::Fat {
                volume: None,
                cursor: fat32::FileRead::new(cluster, size, offset),
            },
            File::Tmp { at, len } => Self::Tmp {
                at,
                len,
                offset: offset as usize,
            },
        }
    }

    pub(crate) fn step(&mut self, into: &mut [u8]) -> Result<Option<usize>, Error> {
        match self {
            Self::Fat { volume, cursor } => {
                let mounted = match volume {
                    Some(mounted) => mounted,
                    None => volume.insert(crate::fs::mount().ok_or(Error::NoVolume)??),
                };
                Ok(mounted.read_step(cursor, into)?)
            }
            Self::Tmp { at, len, offset } => Ok(Some(crate::tmpfs::read(*at, *len, *offset, into))),
        }
    }
}

pub(crate) fn read(file: File, offset: u32, into: &mut [u8]) -> Result<usize, Error> {
    let mut read = Read::new(file, offset);
    loop {
        if let Some(done) = read.step(into)? {
            return Ok(done);
        }
    }
}

pub(crate) fn enumerate(
    directory: Directory,
    mut found: impl FnMut(&[u8], bool) -> bool,
) -> Result<(), Error> {
    match directory {
        Directory::Fat { cluster } => {
            let mut volume = crate::fs::mount()
                .ok_or(Error::NoVolume)?
                .map_err(Error::from)?;
            let mut cursor = fat32::DirectoryCursor::new(cluster);
            loop {
                let chunk = volume.directory_chunk(&mut cursor).map_err(Error::from)?;
                for entry in chunk.entries() {
                    if !found(entry.name(), entry.is_directory()) {
                        return Ok(());
                    }
                }
                if cursor.is_done() {
                    return Ok(());
                }
            }
        }
        Directory::Tmp { index } => {
            let listing = crate::tmpfs::list(index).ok_or(Error::NotFound)?;
            for entry in listing.entries() {
                if !found(entry.name(), entry.is_directory()) {
                    break;
                }
            }
            Ok(())
        }
        Directory::Dev => {
            crate::devfs::walk(found);
            Ok(())
        }
    }
}
