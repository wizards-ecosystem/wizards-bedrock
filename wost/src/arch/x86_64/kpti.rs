use core::sync::atomic::Ordering;

use x86_paging::PAGE_SIZE;
use x86_paging::kpti::EnclavePermission;

use super::cpu;
use super::interrupt;
use super::paging::AddressSpaceRoots;
use super::percpu;
use super::segment;
use super::task::KernelStackTop;
use crate::boot::{self, Section};

pub(super) const IMAGE_MAPPINGS: usize = 4;
const KERNEL_HALF_START: u64 = 0xffff_8000_0000_0000;
const STACK_ALIGN: u64 = 16;
pub(super) const ROUTE_EMPTY: u64 = 0;
const ROUTE_PUBLISHED: u64 = 1;
const ROUTE_UPDATING: u64 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct EnclaveMapping {
    section: Section,
    full: EnclavePermission,
    stripped: EnclavePermission,
}

impl EnclaveMapping {
    pub(super) const fn new(
        section: Section,
        full: EnclavePermission,
        stripped: EnclavePermission,
    ) -> Self {
        Self {
            section,
            full,
            stripped,
        }
    }

    pub(super) const fn section(self) -> Section {
        self.section
    }

    pub(super) const fn full_access(self) -> EnclavePermission {
        self.full
    }

    pub(super) const fn stripped_access(self) -> EnclavePermission {
        self.stripped
    }
}

// The image's entry sections and the entry areas of processors `0..areas`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct EntryEnclave {
    image: [EnclaveMapping; IMAGE_MAPPINGS],
    areas: usize,
}

impl EntryEnclave {
    pub(super) fn mappings(self) -> impl Iterator<Item = EnclaveMapping> {
        self.image
            .into_iter()
            .chain((0..self.areas).flat_map(percpu::area_mappings))
    }

    pub(super) fn guards(self) -> impl Iterator<Item = Section> {
        (0..self.areas).flat_map(percpu::area_guards)
    }
}

pub(super) fn image_enclave() -> Option<[EnclaveMapping; IMAGE_MAPPINGS]> {
    use EnclavePermission::{Executable, ReadOnly, Writable};

    let raw = boot::sections().entry_enclave;
    let exact = [raw.text, raw.rodata, raw.tables, raw.data]
        .into_iter()
        .all(page_exact);
    let ordered = raw.text.end <= raw.rodata.start
        && raw.rodata.end <= raw.tables.start
        && raw.tables.end == raw.data.start;
    if !exact || !ordered {
        return None;
    }
    Some([
        EnclaveMapping::new(raw.text, Executable, Executable),
        EnclaveMapping::new(raw.rodata, ReadOnly, ReadOnly),
        EnclaveMapping::new(raw.tables, Writable, ReadOnly),
        EnclaveMapping::new(raw.data, Writable, ReadOnly),
    ])
}

// Freezes the processor set: a stripped root holds only the areas that existed when it was built.
pub(super) fn entry_enclave() -> Option<EntryEnclave> {
    let areas = percpu::freeze_areas();
    if areas == 0 {
        return None;
    }
    Some(EntryEnclave {
        image: image_enclave()?,
        areas,
    })
}

const fn page_exact(section: Section) -> bool {
    section.start < section.end
        && section.start.is_multiple_of(PAGE_SIZE)
        && section.end.is_multiple_of(PAGE_SIZE)
}

const fn route_roots_are_valid(full: u64, stripped: u64) -> bool {
    full != stripped && full.is_multiple_of(PAGE_SIZE) && stripped.is_multiple_of(PAGE_SIZE)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum RouteError {
    SharedRoot,
    InvalidRoot,
    InvalidTaskStack,
    InvalidEnclave,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Route {
    full: u64,
    stripped: u64,
    retain_tags: u64,
    flush_full: bool,
}

impl Route {
    fn new(roots: AddressSpaceRoots, stripped: u64) -> Self {
        let full = roots.full_root().get();
        if let Some(load) = percpu::current().select_pcids(roots.context()) {
            if load.flushes() {
                cpu::invalidate_pcid(load.stripped_pcid());
            }
            Self {
                full: full | u64::from(load.full_pcid()),
                stripped: stripped | u64::from(load.stripped_pcid()),
                retain_tags: cpu::CR3_NO_FLUSH,
                flush_full: load.flushes(),
            }
        } else {
            Self {
                full,
                stripped,
                retain_tags: 0,
                flush_full: false,
            }
        }
    }

    pub(super) const fn full_load(self) -> u64 {
        if self.flush_full {
            self.full
        } else {
            self.full | self.retain_tags
        }
    }

    pub(super) const fn needs_full_flush(self) -> bool {
        self.flush_full
    }
}

// A refusal leaves `ROUTE_UPDATING`, which assembly treats as no entry authority.
pub(super) fn publish_route(
    roots: AddressSpaceRoots,
    stack: KernelStackTop<'_>,
) -> Result<Route, RouteError> {
    assert!(
        !interrupt::are_enabled(),
        "a paired entry route changes only with interrupts excluded"
    );
    let page = percpu::entry();
    assert!(
        page.route_state.load(Ordering::Acquire) == ROUTE_UPDATING,
        "a paired entry route publishes only inside a route transaction"
    );
    let Some(stripped) = roots.stripped_root() else {
        return Err(RouteError::SharedRoot);
    };
    let full = roots.full_root();
    if !route_roots_are_valid(full.get(), stripped.get()) {
        return Err(RouteError::InvalidRoot);
    }
    if !percpu::on_entry_area() || entry_enclave().is_none() {
        return Err(RouteError::InvalidEnclave);
    }
    let task_stack_top = stack.address();
    if task_stack_top < KERNEL_HALF_START || !task_stack_top.is_multiple_of(STACK_ALIGN) {
        return Err(RouteError::InvalidTaskStack);
    }

    let route = Route::new(roots, stripped.get());
    page.full_root.store(route.full, Ordering::Relaxed);
    page.stripped_root.store(route.stripped, Ordering::Relaxed);
    page.retain_tags.store(route.retain_tags, Ordering::Relaxed);
    page.task_stack_top.store(task_stack_top, Ordering::Relaxed);
    Ok(route)
}

pub(super) fn begin_route_update() {
    assert!(
        !interrupt::are_enabled(),
        "a paired entry route changes only with interrupts excluded"
    );
    percpu::entry()
        .route_state
        .store(ROUTE_UPDATING, Ordering::Release);
}

pub(super) fn clear_route() {
    assert!(
        !interrupt::are_enabled(),
        "a paired entry route clears only with interrupts excluded"
    );
    let page = percpu::entry();
    assert!(
        page.route_state.load(Ordering::Acquire) == ROUTE_UPDATING,
        "a paired entry route clears only inside a route transaction"
    );
    page.full_root.store(0, Ordering::Relaxed);
    page.stripped_root.store(0, Ordering::Relaxed);
    page.retain_tags.store(0, Ordering::Relaxed);
    page.task_stack_top.store(0, Ordering::Relaxed);
    page.route_state.store(ROUTE_EMPTY, Ordering::Release);
}

pub(super) fn install_transition_rsp0() -> bool {
    let page = percpu::entry();
    if page.route_state.load(Ordering::Acquire) != ROUTE_UPDATING {
        return false;
    }
    let Some(top) = page.transition_stack_top() else {
        return false;
    };
    segment::write_transition_stack(TransitionStackTop(top));
    true
}

pub(super) fn finish_route_update(route: Route) -> bool {
    assert!(
        !interrupt::are_enabled(),
        "a paired entry route finishes only with interrupts excluded"
    );
    let page = percpu::entry();
    if page.route_state.load(Ordering::Acquire) != ROUTE_UPDATING
        || cpu::page_table_register() != route.full
        || page.full_root.load(Ordering::Acquire) != route.full
        || page.stripped_root.load(Ordering::Acquire) != route.stripped
        || page.retain_tags.load(Ordering::Acquire) != route.retain_tags
        || !rsp0_is_transition_stack()
    {
        return false;
    }
    page.route_state.store(ROUTE_PUBLISHED, Ordering::Release);
    true
}

fn rsp0_is_transition_stack() -> bool {
    percpu::entry()
        .transition_stack_top()
        .is_some_and(|top| segment::kernel_stack() == top)
}

pub(super) fn entry_is_ready() -> bool {
    let page = percpu::entry();
    page.route_state.load(Ordering::Acquire) == ROUTE_PUBLISHED
        && cpu::page_table_register() == page.full_root.load(Ordering::Relaxed)
        && entry_enclave().is_some()
        && rsp0_is_transition_stack()
}

pub(super) fn entry_is_ready_for(roots: AddressSpaceRoots, stack: KernelStackTop<'_>) -> bool {
    let page = percpu::entry();
    entry_is_ready()
        && roots.stripped_root().is_some()
        && page.full_root.load(Ordering::Relaxed) & !(PAGE_SIZE - 1) == roots.full_root().get()
        && page.stripped_root.load(Ordering::Relaxed) & !(PAGE_SIZE - 1) == roots.user_root().get()
        && page.task_stack_top.load(Ordering::Acquire) == stack.address()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct TransitionStackTop(u64);

impl TransitionStackTop {
    pub(super) const fn address(self) -> u64 {
        self.0
    }
}
