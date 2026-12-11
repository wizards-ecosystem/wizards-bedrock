use core::fmt;

use fat32::FatError;
use native_abi::directory as page;
use native_abi::limits::PATH_DEPTH;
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

// Each step uses the node it judged and never looks a name up twice.
pub(crate) fn resolve(at: Directory, path: &[u8]) -> Result<Node, Error> {
    let mut components = [b"".as_slice(); PATH_DEPTH];
    let depth = path_walk::split(path, &mut components)?;

    // `.` and `a/..` name the starting directory, which only a rights-checked duplicate may copy.
    if depth == 0 {
        return Err(Error::Path(PathError::Empty));
    }

    match at {
        Directory::Fat { cluster } => resolve_in_fat(cluster, &components[..depth]),
        Directory::Tmp { index } => resolve_in_tmp(index, &components[..depth]),
        Directory::Dev => resolve_in_dev(&components[..depth]),
    }
}

fn resolve_in_tmp(from: usize, components: &[&[u8]]) -> Result<Node, Error> {
    let mut directory = from;

    for (index, name) in components.iter().enumerate() {
        let found = crate::tmpfs::lookup(directory, name).ok_or(Error::NotFound)?;
        let is_last = index + 1 == components.len();

        match found {
            crate::tmpfs::Found::Directory(next) => {
                if is_last {
                    return Ok(Node::Directory(Directory::Tmp { index: next }));
                }
                directory = next;
            }
            crate::tmpfs::Found::File { at, len } => {
                if !is_last {
                    // A file walked through would be answered from whatever its bytes say.
                    return Err(Error::NotADirectory);
                }
                return Ok(Node::File(File::Tmp { at, len }));
            }
        }
    }

    Err(Error::NotFound)
}

fn resolve_in_dev(components: &[&[u8]]) -> Result<Node, Error> {
    let (first, rest) = components.split_first().ok_or(Error::NotFound)?;
    let device = crate::devfs::lookup(first).ok_or(Error::NotFound)?;
    if rest.is_empty() {
        Ok(Node::Device(device))
    } else {
        Err(Error::NotADirectory)
    }
}

fn resolve_in_fat(from: u32, components: &[&[u8]]) -> Result<Node, Error> {
    let mut volume = crate::fs::mount()
        .ok_or(Error::NoVolume)?
        .map_err(Error::from)?;
    let entry = volume.resolve(from, components).map_err(Error::from)?;
    Ok(if entry.is_directory() {
        Node::Directory(Directory::Fat {
            cluster: entry.cluster,
        })
    } else {
        Node::File(File::Fat {
            cluster: entry.cluster,
            size: entry.size,
        })
    })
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
