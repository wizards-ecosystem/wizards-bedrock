mod activation;
mod code;
mod device;
mod direct;
mod error;
mod flush;
mod map;
mod reclaim;
mod roots;
mod stack;
mod user;
mod walk;

pub use activation::activate;
pub(crate) use activation::{active_root, is_active};
pub(super) use code::CodePlace;
pub use code::{Code, SealedCode};
pub use device::{
    AdmittedDeviceRange, BarMapFailure, BarUnmapFailure, BarUnmapOutcome, DeviceMapping,
    DeviceUnmapFailure, ReleasableDevice, RetiringDevice, admit_device_range,
};
pub(crate) use direct::{DirectAccess, set_direct_access};
pub use error::{ActivateError, MapError, ReclaimError, ReclaimFailure, UserMapError};
pub(crate) use flush::answer as answer_shootdown;
pub use flush::{Flush, recall_borrowed};
pub use map::{BootRegion, Unmapped};
pub(crate) use stack::TaskStack;
pub use stack::{MappedStack, PinnedStack, RetiredTask, TaskSlot};
pub use user::{FrameRef, FrameRun, Pruned, UserAccess};
pub use walk::stale_kernel_write;
pub use walk::translate;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use x86_paging::kpti::shared_user_link_matches;
use x86_paging::{ENTRIES, Flags};

use super::cpu;
use super::kpti;
use super::percpu;
use super::task::Released;
use crate::mm::pool::{ArenaId, Earmark, FrameKind};
use crate::mm::{self, PhysicalAddress};
use crate::sync::{Leaf, SpinLock};
use code::{CODE_WINDOW_END, CODE_WINDOW_START, code_window_overlap};
use device::{DEVICE_WINDOW_END, DEVICE_WINDOW_START, DeviceExtent};
use map::Grain;
use stack::{StackIdentity, protected_stack_overlap};
use walk::{
    Entries, EntrySlot, clear_mapping_slot, current_mapping_root, direct_map_gap, entry_slot,
    handed_out_gap, kernel_image_gap, leaf_in, translate_in, visit_present_leaves, walk,
};

#[derive(Debug)]
pub struct AddressSpace {
    roots: Option<AddressSpaceRoots>,
    devices: Vec<Option<DeviceExtent>>,
    tables: Vec<PhysicalAddress>,
    // A user space's roots and every table a mapped frame needed are frames of this arena, named
    // only by their links.
    arena: Option<ArenaId>,
    arena_tables: usize,
    reach: Reach,
    // Bindings handed out and not yet given back, one per thread that may run on these roots.
    bindings: u32,
    entry_enclave_ready: bool,
    owned_pages: usize,
    referenced_pages: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TableRoot {
    Full,
    Stripped,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AddressSpaceRoots {
    full: PhysicalAddress,
    user: PhysicalAddress,
    context: u64,
}

static NEXT_CONTEXT: AtomicU64 = AtomicU64::new(1);

impl AddressSpaceRoots {
    const fn shared(full: PhysicalAddress) -> Self {
        Self {
            full,
            user: full,
            context: 0,
        }
    }

    fn paired(full: PhysicalAddress, stripped: PhysicalAddress) -> Self {
        let Ok(context) = NEXT_CONTEXT.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            tlb_generation::advance,
        ) else {
            panic!("address-space identities exhausted");
        };
        Self {
            full,
            user: stripped,
            context,
        }
    }

    pub(super) const fn context(self) -> u64 {
        self.context
    }

    pub(crate) const fn full_root(self) -> PhysicalAddress {
        self.full
    }

    pub(crate) const fn user_root(self) -> PhysicalAddress {
        self.user
    }

    pub(crate) const fn stripped_root(self) -> Option<PhysicalAddress> {
        if self.is_paired() {
            Some(self.user_root())
        } else {
            None
        }
    }

    pub(crate) const fn is_paired(self) -> bool {
        self.user.get() != self.full.get()
    }

    const fn contains(self, root: PhysicalAddress) -> bool {
        let root = root.get();
        self.full.get() == root || self.is_paired() && self.user_root().get() == root
    }

    const fn frames(self) -> usize {
        if self.is_paired() { 2 } else { 1 }
    }
}

// A user space shares the kernel tables by reference, so it may change only its lower half.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reach {
    Everywhere,
    UserHalfOnly,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UserRootKind {
    Shared,
    Paired,
}

// A literal because the C header reads this ABI value.
pub const USER_END: u64 = 0x0000_8000_0000_0000;

const _: () = assert!(
    USER_END == x86_paging::USER_END,
    "the ABI user end must match the paging layout"
);

// This also refuses the canonical hole at any walk width.
pub(crate) const fn is_user_address(address: u64) -> bool {
    address < USER_END
}

// `GLOBAL` would evade the root-load flush an inactive mutable root relies on.
const NOT_THE_CALLERS: Flags = Flags::OWNED.union(Flags::HUGE).union(Flags::GLOBAL);

const CACHE_TYPE: Flags = Flags::NO_CACHE.union(Flags::WRITE_THROUGH);

// RAM keeps its write-back direct-map type in every mapping; another type corrupts it.
fn ram_cache_policy(virtual_base: u64, flags: Flags) -> Result<(), MapError> {
    if flags.intersection(CACHE_TYPE) != Flags::NONE {
        return Err(MapError::CacheAlias(virtual_base));
    }
    Ok(())
}

impl AddressSpace {
    pub fn new() -> Result<Self, MapError> {
        let frame = mm::allocate_table().ok_or(MapError::OutOfMemory)?;
        let root = frame.address();
        core::mem::forget(frame);
        Ok(Self {
            roots: Some(AddressSpaceRoots::shared(root)),
            devices: Vec::new(),
            tables: Vec::new(),
            arena: None,
            arena_tables: 0,
            bindings: 0,
            entry_enclave_ready: true,
            reach: Reach::Everywhere,
            owned_pages: 0,
            referenced_pages: 0,
        })
    }

    pub const fn root(&self) -> PhysicalAddress {
        match self.roots {
            Some(roots) => roots.full_root(),
            None => panic!("a reclaimed address space has no root"),
        }
    }

    pub fn table_frames(&self) -> usize {
        let roots = match self.reach {
            Reach::Everywhere => self.roots.map_or(0, AddressSpaceRoots::frames),
            Reach::UserHalfOnly => 0,
        };
        roots + self.tables.len() + self.arena_tables
    }

    const fn roots(&self) -> AddressSpaceRoots {
        match self.roots {
            Some(roots) => roots,
            None => panic!("a reclaimed address space has no roots"),
        }
    }

    pub fn lookup(&self, virtual_address: u64) -> Option<(PhysicalAddress, Flags)> {
        // Reclaim removes the root owner; no later read may walk its recycled frame.
        if self.is_reclaimed() {
            return None;
        }
        translate_in(self.root(), virtual_address)
    }

    // Activation freezes higher-half top-level entries, so kernel maps reach every user root.
    pub fn for_user(tables: &mut Earmark) -> Result<Self, MapError> {
        Self::for_user_roots(UserRootKind::Shared, tables)
    }

    pub fn for_user_isolated(tables: &mut Earmark) -> Result<Self, MapError> {
        let enclave = kpti::entry_enclave().ok_or(MapError::EntryEnclaveUnavailable)?;
        let mut space = Self::for_user_roots(UserRootKind::Paired, tables)?;
        if let Err(reason) = space.install_entry_enclave(enclave, tables) {
            if let Err(failure) = space.reclaim(None) {
                panic!("unpublished paired-root cleanup refused: {failure}");
            }
            return Err(reason);
        }
        space.entry_enclave_ready = true;
        Ok(space)
    }

    // The arena frames `for_user` or `for_user_isolated` takes: roots and entry enclave tables.
    pub fn user_root_tables(isolated: bool) -> Option<u32> {
        if !isolated {
            return Some(1);
        }
        kpti::entry_enclave()?
            .mappings()
            .try_fold(2u32, |sum, mapping| {
                let pages = mapping.section().mapped_len() / x86_paging::PAGE_SIZE;
                sum.checked_add(u32::try_from(x86_paging::tables_for(pages)).ok()?)
            })
    }

    fn for_user_roots(kind: UserRootKind, tables: &mut Earmark) -> Result<Self, MapError> {
        if !is_active() {
            return Err(MapError::OutOfMemory);
        }
        // The first user root closes the processor set, so a stop NMI reaches every processor.
        let _ = percpu::freeze_areas();
        let kernel = active_root();
        let full = tables.take(FrameKind::Table).ok_or(MapError::OutOfMemory)?;
        let stripped = match kind {
            UserRootKind::Shared => None,
            UserRootKind::Paired => {
                Some(tables.take(FrameKind::Table).ok_or(MapError::OutOfMemory)?)
            }
        };
        let arena_tables = 1 + usize::from(stripped.is_some());
        let full_root = full.into_link();

        let from = Entries::at(kernel)?;
        let into = Entries::at(full_root)?;
        for index in ENTRIES / 2..ENTRIES {
            into.slot(index).write(from.slot(index).read());
        }

        let roots = match stripped {
            Some(stripped) => AddressSpaceRoots::paired(full_root, stripped.into_link()),
            None => AddressSpaceRoots::shared(full_root),
        };
        Ok(Self {
            roots: Some(roots),
            devices: Vec::new(),
            tables: Vec::new(),
            arena: Some(tables.arena()),
            arena_tables,
            reach: Reach::UserHalfOnly,
            bindings: 0,
            entry_enclave_ready: kind == UserRootKind::Shared,
            owned_pages: 0,
            referenced_pages: 0,
        })
    }

    // A binding given back once its thread is dead and off every processor; the last one goes to
    // `reclaim` or here.
    pub fn unbind(&mut self, released: Released) -> Result<(), Released> {
        if self.bindings == 0 || self.roots != Some(released.roots()) {
            return Err(released);
        }
        self.bindings -= 1;
        Ok(())
    }

    pub fn bind(&mut self) -> Result<Binding, ActivateError> {
        if !is_active() || self.bindings == u32::MAX {
            return Err(ActivateError::AlreadyActive);
        }
        // A reclaimed space's root would read as frame zero and then be installed.
        if self.is_reclaimed() {
            return Err(ActivateError::Reclaimed);
        }
        if self.reach != Reach::UserHalfOnly {
            return Err(ActivateError::NotAUserSpace);
        }
        if !self.entry_enclave_ready {
            return Err(ActivateError::EntryEnclaveIncomplete);
        }
        let roots = self.roots();
        if let Some(stripped) = roots.stripped_root() {
            let full =
                Entries::at(roots.full_root()).map_err(|_| ActivateError::UserHalfDiffers(0))?;
            let stripped = Entries::at(stripped).map_err(|_| ActivateError::UserHalfDiffers(0))?;
            for index in 0..ENTRIES / 2 {
                if !shared_user_link_matches(full.slot(index).read(), stripped.slot(index).read()) {
                    return Err(ActivateError::UserHalfDiffers(index));
                }
            }
        }
        let unreachable = |_| ActivateError::KernelHalfDiffers(ENTRIES / 2);
        let kernel = Entries::at(active_root()).map_err(unreachable)?;
        let user = Entries::at(self.root()).map_err(unreachable)?;
        for index in ENTRIES / 2..ENTRIES {
            let expected = kernel.slot(index).read();
            let found = user.slot(index).read();
            if !expected.table_identity_matches(found) {
                return Err(ActivateError::KernelHalfDiffers(index));
            }
        }
        self.bindings += 1;
        Ok(Binding {
            roots,
            counter: cpu::CounterAccess::Trapped,
        })
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        // Unreclaimed tables may still be walked, so they stay charged until the arena dissolves.
        self.each_arena_table(mm::pool::ArenaFrame::surrender);
    }
}

// The boot thread's and one per application processor the kernel may start.
const MAX_PERMANENT_STACKS: usize = 16;

static PERMANENT_STACKS: SpinLock<Leaf, [Option<StackIdentity>; MAX_PERMANENT_STACKS]> =
    SpinLock::new([None; MAX_PERMANENT_STACKS]);

static TASK_WINDOW: SpinLock<Leaf, Option<stack::Window>> = SpinLock::new(None);

pub(crate) fn force_unlock(panic: &crate::panic::PanicToken) {
    PERMANENT_STACKS.force_unlock(panic);
    TASK_WINDOW.force_unlock(panic);
}

// Not `Clone`: the space counts each one it hands out, and reclaims its tables only once every one
// came back released.
#[derive(Debug)]
pub struct Binding {
    roots: AddressSpaceRoots,
    counter: cpu::CounterAccess,
}

impl Binding {
    pub(crate) const fn roots(&self) -> AddressSpaceRoots {
        self.roots
    }

    pub(crate) const fn counter(&self) -> cpu::CounterAccess {
        self.counter
    }

    // The access every thread bound to this space has to the counter while it runs.
    #[must_use]
    pub const fn with_counter(self, counter: cpu::CounterAccess) -> Self {
        Self { counter, ..self }
    }
}
