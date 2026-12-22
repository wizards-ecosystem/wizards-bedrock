use native_abi::Rights;
use native_abi::policy::object;
use world_tree::NodeRef;

use crate::arena::Local;
use crate::channel::{self, Endpoint};
use crate::extension::{self, Extension};
use crate::guest::{self, Guest};
use crate::memory::{self, Foreign, MemoryObject};
use crate::process::{self, Observation, ProcessRef};
use crate::queue::{self, Caller, NetworkQueue};
use crate::space::{self, Staged};
use crate::world::World;
use crate::world::recording::{self, Log};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum ObjectType {
    Endpoint = object::ENDPOINT,
    File = object::FILE,
    Directory = object::DIRECTORY,
    Memory = object::MEMORY,
    World = object::WORLD,
    Reply = object::REPLY,
    Space = object::SPACE,
    Process = object::PROCESS,
    CodeQuota = object::CODE_QUOTA,
    Console = object::CONSOLE,
    Input = object::INPUT,
    ImageStore = object::IMAGE_STORE,
    StoredImage = object::STORED_IMAGE,
    Snapshot = object::SNAPSHOT,
    Guest = object::GUEST,
    NetworkQueue = object::NETWORK_QUEUE,
    Event = object::EVENT,
    Extension = object::EXTENSION,
    Log = object::LOG,
    Trace = object::TRACE,
}

impl ObjectType {
    pub(crate) const fn per_type_rights(self) -> Rights {
        match self {
            Self::Endpoint | Self::NetworkQueue => Rights::READ.union(Rights::WRITE),
            Self::File | Self::Input | Self::ImageStore | Self::StoredImage | Self::Trace => {
                Rights::READ
            }
            Self::Directory => Rights::TRAVERSE.union(Rights::ENUMERATE),
            Self::Memory => Rights::READ
                .union(Rights::WRITE)
                .union(Rights::EXECUTE)
                .union(Rights::MAP),
            Self::World => Rights::SPAWN.union(Rights::KILL).union(Rights::FREEZE),
            Self::Reply | Self::Console | Self::Event | Self::Extension | Self::Log => {
                Rights::WRITE
            }
            Self::Space => Rights::MAP,
            Self::Process => Rights::NONE,
            Self::Snapshot => Rights::SPAWN.union(Rights::INSPECT),
            Self::CodeQuota => Rights::MODIFY.union(Rights::WRITE),
            Self::Guest => Rights::READ.union(Rights::WRITE).union(Rights::EXECUTE),
        }
    }

    const fn from_code(code: u64) -> Option<Self> {
        Some(match code {
            0 => Self::Endpoint,
            1 => Self::File,
            2 => Self::Directory,
            3 => Self::Memory,
            4 => Self::World,
            5 => Self::Reply,
            6 => Self::Space,
            7 => Self::Process,
            8 => Self::CodeQuota,
            9 => Self::Console,
            10 => Self::Input,
            11 => Self::ImageStore,
            12 => Self::StoredImage,
            13 => Self::Snapshot,
            14 => Self::Guest,
            15 => Self::NetworkQueue,
            16 => Self::Event,
            17 => Self::Extension,
            18 => Self::Log,
            19 => Self::Trace,
            _ => return None,
        })
    }
}

pub(crate) const fn file(file: crate::vfs::File) -> ObjectRef {
    ObjectRef::File(file)
}

pub(crate) const fn directory(directory: crate::vfs::Directory) -> ObjectRef {
    ObjectRef::Directory(directory)
}

// An object reference and its rights as plain bytes, so a frame can hold it; zero is none.
pub(crate) const TRANSIT: usize = 40;

// A copy names the object; only `acquire` and `release` change what keeps it alive.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ObjectRef {
    Endpoint(Local<Endpoint>),
    File(crate::vfs::File),
    Directory(crate::vfs::Directory),
    Memory(Local<MemoryObject>),
    // Weak: a shareable object of another world, mapped only through a slot its owner prepaid.
    ForeignMemory(Foreign),
    // Weak: a world handle never keeps its world alive, and resolves under a pin or answers `DEAD`.
    World(NodeRef),
    // Weak and single-use: the call it answers lives in its caller's queue.
    Reply(Caller),
    // A staged address space no process has yet; it never leaves its world.
    Space(Local<Staged>),
    // The spawner's observation of a process; it never leaves its world.
    Process(Local<Observation>),
    // Weak: the code quota of a world, which execute seals are charged to.
    CodeQuota(NodeRef),
    Console,
    Input,
    ImageStore,
    StoredImage(image_store::Digest),
    Snapshot(Local<crate::world::snapshot::Snapshot>),
    // It never leaves its world, and has one handle.
    Guest(Local<Guest>),
    // Weak: one receive and transmit pair of a network card, for one loan. It has one handle.
    NetworkQueue(NetworkQueue),
    // Weak: one process's event count, which any world may be given to raise.
    Event(ProcessRef),
    // It never leaves its world, and has one handle.
    Extension(Local<Extension>),
    // A recorded world's log. It never leaves its world, and has one handle.
    Log(Local<Log>),
    // What every processor did, so it never leaves the root world.
    Trace,
    // An object whose world died in transit, or that may not enter its holder's world: every use
    // answers `DEAD`.
    Dead(ObjectType),
}

impl ObjectRef {
    pub(crate) fn kind(&self) -> ObjectType {
        match self {
            Self::Endpoint(_) => ObjectType::Endpoint,
            Self::File(_) => ObjectType::File,
            Self::Directory(_) => ObjectType::Directory,
            Self::Memory(_) | Self::ForeignMemory(_) => ObjectType::Memory,
            Self::World(_) => ObjectType::World,
            Self::Reply(_) => ObjectType::Reply,
            Self::Space(_) => ObjectType::Space,
            Self::Process(_) => ObjectType::Process,
            Self::CodeQuota(_) => ObjectType::CodeQuota,
            Self::Console => ObjectType::Console,
            Self::Input => ObjectType::Input,
            Self::ImageStore => ObjectType::ImageStore,
            Self::StoredImage(_) => ObjectType::StoredImage,
            Self::Snapshot(_) => ObjectType::Snapshot,
            Self::Guest(_) => ObjectType::Guest,
            Self::NetworkQueue(_) => ObjectType::NetworkQueue,
            Self::Event(_) => ObjectType::Event,
            Self::Extension(_) => ObjectType::Extension,
            Self::Log(_) => ObjectType::Log,
            Self::Trace => ObjectType::Trace,
            Self::Dead(kind) => *kind,
        }
    }

    pub(crate) const fn as_file(&self) -> Option<&crate::vfs::File> {
        match self {
            Self::File(file) => Some(file),
            Self::Endpoint(_)
            | Self::Directory(_)
            | Self::Memory(_)
            | Self::ForeignMemory(_)
            | Self::World(_)
            | Self::Reply(_)
            | Self::Space(_)
            | Self::Process(_)
            | Self::CodeQuota(_)
            | Self::Console
            | Self::Input
            | Self::ImageStore
            | Self::StoredImage(_)
            | Self::Snapshot(_)
            | Self::Guest(_)
            | Self::NetworkQueue(_)
            | Self::Event(_)
            | Self::Extension(_)
            | Self::Log(_)
            | Self::Trace
            | Self::Dead(_) => None,
        }
    }

    pub(crate) const fn as_directory(&self) -> Option<&crate::vfs::Directory> {
        match self {
            Self::Directory(directory) => Some(directory),
            Self::Endpoint(_)
            | Self::File(_)
            | Self::Memory(_)
            | Self::ForeignMemory(_)
            | Self::World(_)
            | Self::Reply(_)
            | Self::Space(_)
            | Self::Process(_)
            | Self::CodeQuota(_)
            | Self::Console
            | Self::Input
            | Self::ImageStore
            | Self::StoredImage(_)
            | Self::Snapshot(_)
            | Self::Guest(_)
            | Self::NetworkQueue(_)
            | Self::Event(_)
            | Self::Extension(_)
            | Self::Log(_)
            | Self::Trace
            | Self::Dead(_) => None,
        }
    }

    // Whether the object, in a table or message of `from`, belongs to a world other than `here`.
    pub(crate) fn is_foreign(self, from: NodeRef, here: NodeRef) -> bool {
        let home = match self {
            Self::Endpoint(_)
            | Self::Memory(_)
            | Self::Space(_)
            | Self::Process(_)
            | Self::Snapshot(_)
            | Self::Guest(_)
            | Self::Extension(_)
            | Self::Log(_) => from,
            Self::ForeignMemory(memory) => memory.world,
            Self::World(node) | Self::CodeQuota(node) => node,
            Self::Reply(caller) => caller.world(),
            Self::Event(process) => process.world(),
            // Of no one world.
            Self::File(_)
            | Self::Directory(_)
            | Self::Console
            | Self::Input
            | Self::ImageStore
            | Self::StoredImage(_)
            | Self::NetworkQueue(_)
            | Self::Trace
            | Self::Dead(_) => here,
        };
        home != here
    }

    pub(crate) fn encode(self, rights: Rights, origin: NodeRef) -> [u8; TRANSIT] {
        let mut bytes = [0; TRANSIT];
        bytes[4..8].copy_from_slice(&rights.bits().to_le_bytes());
        let (tag, [first, second, third]): (u8, [u64; 3]) = match self {
            Self::Endpoint(endpoint) => (1, [endpoint.to_bits(), 0, 0]),
            Self::Memory(memory) => (2, [memory.to_bits(), 0, 0]),
            Self::World(node) => (3, [u64::from(node.node), u64::from(node.generation), 0]),
            Self::File(crate::vfs::File::Fat { cluster, size }) => {
                (4, [u64::from(cluster), u64::from(size), 0])
            }
            Self::File(crate::vfs::File::Tmp { at, len }) => (5, [at as u64, len as u64, 0]),
            Self::Directory(crate::vfs::Directory::Fat { cluster }) => {
                (6, [u64::from(cluster), 0, 0])
            }
            Self::Directory(crate::vfs::Directory::Tmp { index }) => (7, [index as u64, 0, 0]),
            Self::Directory(crate::vfs::Directory::Dev) => (8, [0; 3]),
            Self::Dead(kind) => (9, [kind as u64, 0, 0]),
            Self::Reply(caller) => (10, caller.to_words()),
            Self::ForeignMemory(Foreign { world, memory }) => (
                11,
                [
                    memory.to_bits(),
                    u64::from(world.node),
                    u64::from(world.generation),
                ],
            ),
            Self::Space(staged) => (12, [staged.to_bits(), 0, 0]),
            Self::Process(observation) => (13, [observation.to_bits(), 0, 0]),
            Self::CodeQuota(node) => (14, [u64::from(node.node), u64::from(node.generation), 0]),
            Self::Console => (15, [0; 3]),
            Self::Input => (16, [0; 3]),
            Self::ImageStore => (17, [0; 3]),
            Self::Snapshot(image) => (19, [image.to_bits(), 0, 0]),
            Self::Guest(guest) => (20, [guest.to_bits(), 0, 0]),
            Self::NetworkQueue(queue) => {
                let [pair, generation] = queue.to_words();
                (21, [pair, generation, 0])
            }
            Self::Event(process) => {
                let [world, place] = process.to_words();
                (22, [world, place, 0])
            }
            Self::Extension(extension) => (23, [extension.to_bits(), 0, 0]),
            Self::Log(log) => (24, [log.to_bits(), 0, 0]),
            Self::Trace => (25, [0; 3]),
            Self::StoredImage(digest) => {
                // An immutable image has no world-local reference to release.
                bytes[0] = 18;
                bytes[8..].copy_from_slice(&digest);
                return bytes;
            }
        };
        bytes[0] = tag;
        bytes[8..16].copy_from_slice(&first.to_le_bytes());
        bytes[16..24].copy_from_slice(&second.to_le_bytes());
        bytes[24..32].copy_from_slice(&third.to_le_bytes());
        bytes[32..36].copy_from_slice(&origin.node.to_le_bytes());
        bytes[36..].copy_from_slice(&origin.generation.to_le_bytes());
        bytes
    }

    // Only what `encode` wrote is ever decoded, so the narrowing casts are exact.
    pub(crate) fn decode(bytes: [u8; TRANSIT]) -> Option<(Self, Rights, NodeRef)> {
        let word = |at: usize| {
            let mut word = [0; 8];
            word.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(word)
        };
        let (first, second, third) = (word(8), word(16), word(24));
        let rights =
            Rights::from_bits(u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]))?;
        let object = match bytes[0] {
            1 => Self::Endpoint(Local::from_bits(first)),
            2 => Self::Memory(Local::from_bits(first)),
            3 => Self::World(NodeRef {
                node: first as u32,
                generation: second as u32,
            }),
            4 => Self::File(crate::vfs::File::Fat {
                cluster: first as u32,
                size: second as u32,
            }),
            5 => Self::File(crate::vfs::File::Tmp {
                at: first as usize,
                len: second as usize,
            }),
            6 => Self::Directory(crate::vfs::Directory::Fat {
                cluster: first as u32,
            }),
            7 => Self::Directory(crate::vfs::Directory::Tmp {
                index: first as usize,
            }),
            8 => Self::Directory(crate::vfs::Directory::Dev),
            9 => Self::Dead(ObjectType::from_code(first)?),
            10 => Self::Reply(Caller::from_words([first, second, third])),
            11 => Self::ForeignMemory(Foreign {
                world: NodeRef {
                    node: second as u32,
                    generation: third as u32,
                },
                memory: Local::from_bits(first),
            }),
            12 => Self::Space(Local::from_bits(first)),
            13 => Self::Process(Local::from_bits(first)),
            14 => Self::CodeQuota(NodeRef {
                node: first as u32,
                generation: second as u32,
            }),
            15 => Self::Console,
            16 => Self::Input,
            17 => Self::ImageStore,
            18 => Self::StoredImage(bytes[8..].try_into().ok()?),
            19 => Self::Snapshot(Local::from_bits(first)),
            20 => Self::Guest(Local::from_bits(first)),
            21 => Self::NetworkQueue(NetworkQueue::from_words([first, second])),
            22 => Self::Event(ProcessRef::from_words([first, second])),
            23 => Self::Extension(Local::from_bits(first)),
            24 => Self::Log(Local::from_bits(first)),
            25 => Self::Trace,
            _ => return None,
        };
        let origin = if matches!(object, Self::StoredImage(_)) {
            NodeRef {
                node: 0,
                generation: 0,
            }
        } else {
            NodeRef {
                node: u32::from_le_bytes(bytes[32..36].try_into().ok()?),
                generation: u32::from_le_bytes(bytes[36..].try_into().ok()?),
            }
        };
        Some((object, rights, origin))
    }

    // One more strong reference for a second handle; `false` when the object is already gone or
    // may have only one handle.
    pub(crate) fn acquire(self, world: &World) -> bool {
        match self {
            Self::Endpoint(endpoint) => world.endpoints.acquire(endpoint).is_ok(),
            Self::Memory(memory) => world.memories.acquire(memory).is_ok(),
            Self::Space(staged) => world.staged.acquire(staged).is_ok(),
            Self::Process(observation) => world.observations.acquire(observation).is_ok(),
            Self::File(_)
            | Self::Directory(_)
            | Self::ForeignMemory(_)
            | Self::World(_)
            | Self::CodeQuota(_)
            | Self::Console
            | Self::ImageStore
            | Self::StoredImage(_)
            | Self::Event(_)
            | Self::Trace
            | Self::Dead(_) => true,
            Self::Reply(_)
            | Self::Input
            | Self::Snapshot(_)
            | Self::Guest(_)
            | Self::NetworkQueue(_)
            | Self::Extension(_)
            | Self::Log(_) => false,
        }
    }

    // Never under a pin: a dropped reply right pins its caller's world to abandon the call.
    pub(crate) fn release(self, world: &World) {
        match self {
            Self::Endpoint(endpoint) => channel::release(world, endpoint),
            Self::Memory(memory) => memory::release(world, memory),
            Self::Reply(caller) => queue::abandon(world, caller),
            Self::Space(staged) => space::staged::release(world, staged),
            Self::Process(observation) => process::release(world, observation),
            Self::Input => crate::input::release(),
            Self::Snapshot(local) => crate::world::snapshot::release(world, local),
            Self::Guest(local) => guest::release(world, local),
            Self::Extension(local) => extension::release(world, local),
            Self::Log(local) => recording::release(world, local),
            Self::File(_)
            | Self::Directory(_)
            | Self::ForeignMemory(_)
            | Self::World(_)
            | Self::CodeQuota(_)
            | Self::Console
            | Self::ImageStore
            | Self::StoredImage(_)
            | Self::NetworkQueue(_)
            | Self::Event(_)
            | Self::Trace
            | Self::Dead(_) => {}
        }
    }
}
