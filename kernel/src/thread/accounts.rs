use alloc::boxed::Box;
use alloc::vec::Vec;
use core::num::NonZeroU16;

use service_tree::{Debt, ServiceTree};
use world_tree::{NodeRef, Path};
use wost::mm::pool;

use super::Ready;

const CAPACITY: usize = pool::capacity() as usize;
const _: () = assert!(
    CAPACITY <= u16::MAX as usize,
    "scheduler index exceeds 16 bits"
);

pub(super) type Account = NodeRef;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot(NonZeroU16);

impl Slot {
    fn of(account: Account) -> Self {
        assert!((account.node as usize) < CAPACITY, "invalid scheduler node");
        let Some(index) = NonZeroU16::new((account.node + 1) as u16) else {
            unreachable!("one-based scheduler index cannot be zero");
        };
        Self(index)
    }

    fn index(self) -> usize {
        usize::from(self.0.get() - 1)
    }
}

#[derive(Debug)]
struct Group {
    previous: Option<Slot>,
    next: Option<Slot>,
    active: bool,
    generation: u32,
    ready: Ready,
}

impl Group {
    const EMPTY: Self = Self {
        previous: None,
        next: None,
        active: false,
        generation: 0,
        ready: Ready::EMPTY,
    };
}

const PAGE_BYTES: usize = 4096;
const GROUPS_PER_PAGE: usize = PAGE_BYTES / size_of::<Group>();
const PAGES: usize = CAPACITY.div_ceil(GROUPS_PER_PAGE);
const _: () = assert!(
    PAGES * size_of::<Vec<Group>>() <= PAGE_BYTES,
    "scheduler page list must fit in one page"
);

#[derive(Debug)]
pub(super) struct Groups(Option<Box<[Vec<Group>]>>);

impl Groups {
    const EMPTY: Self = Self(None);

    pub(super) fn prepare() -> Option<Self> {
        let mut pages = Vec::new();
        pages.try_reserve_exact(PAGES).ok()?;
        for index in 0..PAGES {
            let count = (CAPACITY - index * GROUPS_PER_PAGE).min(GROUPS_PER_PAGE);
            let mut page = Vec::new();
            page.try_reserve_exact(count).ok()?;
            page.resize_with(count, || Group::EMPTY);
            pages.push(page);
        }
        Some(Self(Some(pages.into_boxed_slice())))
    }

    fn prepared(&self) -> bool {
        self.0.is_some()
    }

    fn at(&self, slot: Slot) -> &Group {
        let Some(pages) = &self.0 else {
            panic!("scheduler groups were not prepared");
        };
        let index = slot.index();
        &pages[index / GROUPS_PER_PAGE][index % GROUPS_PER_PAGE]
    }

    fn at_mut(&mut self, slot: Slot) -> &mut Group {
        let Some(pages) = &mut self.0 else {
            panic!("scheduler groups were not prepared");
        };
        let index = slot.index();
        &mut pages[index / GROUPS_PER_PAGE][index % GROUPS_PER_PAGE]
    }
}

#[derive(Debug)]
pub(super) struct Accounts {
    tree: ServiceTree<CAPACITY>,
    groups: Groups,
    first: Option<Slot>,
}

impl Accounts {
    pub(super) const EMPTY: Self = Self {
        tree: ServiceTree::EMPTY,
        groups: Groups::EMPTY,
        first: None,
    };

    pub(super) fn install(&mut self, groups: Groups) {
        assert!(!self.prepared(), "scheduler groups already prepared");
        self.groups = groups;
    }

    pub(super) fn discard(&mut self) -> Groups {
        assert!(self.first.is_none(), "scheduler groups are active");
        core::mem::replace(&mut self.groups, Groups::EMPTY)
    }

    pub(super) fn prepared(&self) -> bool {
        self.groups.prepared()
    }

    fn account(&self, slot: Slot) -> Account {
        let index = slot.index();
        Account {
            node: index as u32,
            generation: self.groups.at(slot).generation,
        }
    }

    pub(super) fn ready(&self, account: Account) -> &Ready {
        &self.groups.at(Slot::of(account)).ready
    }

    pub(super) fn ready_mut(&mut self, account: Account) -> &mut Ready {
        &mut self.groups.at_mut(Slot::of(account)).ready
    }

    pub(super) fn activate(&mut self, account: Account, path: &Path) {
        let slot = Slot::of(account);
        let group = self.groups.at_mut(slot);
        if group.active {
            assert_eq!(
                group.generation, account.generation,
                "live scheduler group was reused"
            );
            return;
        }
        self.tree.activate(account, path);
        group.active = true;
        group.generation = account.generation;
        group.next = self.first.replace(slot);
        if let Some(next) = group.next {
            self.groups.at_mut(next).previous = Some(slot);
        }
    }

    pub(super) fn deactivate(&mut self, account: Account) {
        self.tree.deactivate(account);
        let group = self.groups.at_mut(Slot::of(account));
        group.active = false;
        let previous = group.previous.take();
        let next = group.next.take();
        if let Some(previous) = previous {
            self.groups.at_mut(previous).next = next;
        } else {
            self.first = next;
        }
        if let Some(next) = next {
            self.groups.at_mut(next).previous = previous;
        }
    }

    pub(super) fn charge(&mut self, account: Account, path: &Path, ran: u64) {
        self.tree.charge(account, path, ran);
    }

    pub(super) fn take_debt(&mut self, account: Account, path: &Path) -> Option<Debt> {
        self.tree.take_debt(account, path)
    }

    pub(super) fn merge_debt(&mut self, debt: Debt) {
        self.tree.merge_debt(debt);
    }

    pub(super) fn consumed(&self, node: NodeRef) -> u64 {
        self.tree.consumed(node)
    }

    #[cfg(feature = "selftest")]
    pub(super) fn active_for_trace(&self, account: Account) -> bool {
        let group = self.groups.at(Slot::of(account));
        group.active && group.generation == account.generation
    }

    pub(super) fn select(&self) -> Option<Account> {
        self.tree.next()
    }

    pub(super) fn select_without(&mut self, account: Account, path: &Path) -> Option<Account> {
        self.tree.deactivate(account);
        let next = self.tree.next();
        self.tree.activate(account, path);
        next
    }

    pub(super) fn first(&self) -> Option<Account> {
        self.first.map(|slot| self.account(slot))
    }

    pub(super) fn next(&self, account: Account) -> Option<Account> {
        self.groups
            .at(Slot::of(account))
            .next
            .map(|slot| self.account(slot))
    }
}
