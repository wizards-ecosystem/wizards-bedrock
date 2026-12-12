#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use order_tree::{Augment, Node, Store, Tree};
use world_tree::{MAX_DEPTH, NodeRef, Path};

type Id = u16;
type Key = (u64, Id);
type Edge = Node<Id, Key, ()>;

struct Least;

impl Augment for Least {
    type Key = Key;
    type Query = ();
    type Summary = ();

    fn less(a: Key, b: Key) -> bool {
        a < b
    }

    fn combine(_: (), _: ()) {}

    fn holds(_: (), _: ()) -> bool {
        true
    }
}

#[derive(Debug)]
pub struct Debt {
    node: NodeRef,
    local: u64,
    branches: [u64; MAX_DEPTH as usize],
}

#[derive(Clone, Copy, Debug)]
struct Account {
    generation: u32,
    parent: Option<Id>,
    branch: Edge,
    children: Tree<Id>,
    floor: u64,
    local: u64,
    consumed: u64,
    ready: bool,
}

impl Account {
    const EMPTY: Self = Self {
        generation: 0,
        parent: None,
        branch: Node {
            left: None,
            right: None,
            height: 0,
            key: (0, 0),
            own: (),
            summary: (),
        },
        children: Tree::EMPTY,
        floor: 0,
        local: 0,
        consumed: 0,
        ready: false,
    };

    fn record(&mut self, cost: u64) {
        self.consumed = self.consumed.saturating_add(cost);
    }

    fn active(&self) -> bool {
        self.ready || self.children.first().is_some()
    }
}

#[derive(Debug)]
pub struct ServiceTree<const N: usize> {
    accounts: [Account; N],
    root: Option<Id>,
}

impl<const N: usize> Store<Id, Least> for ServiceTree<N> {
    fn node(&self, id: Id) -> Edge {
        self.at(id).branch
    }

    fn set(&mut self, id: Id, node: Edge) {
        self.at_mut(id).branch = node;
    }

    fn same(a: Id, b: Id) -> bool {
        a == b
    }
}

fn id_for(node: NodeRef) -> Id {
    Id::try_from(node.node).unwrap_or_else(|_| panic!("service index overflow"))
}

impl<const N: usize> ServiceTree<N> {
    pub const EMPTY: Self = Self {
        accounts: [Account::EMPTY; N],
        root: None,
    };

    fn at(&self, id: Id) -> &Account {
        &self.accounts[usize::from(id)]
    }

    fn at_mut(&mut self, id: Id) -> &mut Account {
        &mut self.accounts[usize::from(id)]
    }

    fn bind(&mut self, node: NodeRef, parent: Option<Id>) -> Id {
        let id = id_for(node);
        if parent.is_none() {
            self.root = Some(id);
        }
        let account = self.at_mut(id);
        if account.generation != node.generation || account.parent != parent {
            assert!(!account.active(), "a live service account changed identity");
            *account = Account {
                generation: node.generation,
                parent,
                ..Account::EMPTY
            };
        }
        id
    }

    // Each ancestor keeps its slot until its final descendant leaves.
    fn locate(&mut self, node: NodeRef, path: &Path) -> Id {
        let mut parent = None;
        for distance in (0..path.depth()).rev() {
            let Some(ancestor) = path.nearest(distance) else {
                unreachable!("the ancestor lies inside the path")
            };
            parent = Some(self.bind(ancestor, parent));
        }
        self.bind(node, parent)
    }

    fn link(&mut self, parent: Id, child: Id) {
        let mut tree = self.at(parent).children;
        assert!(
            tree.insert::<Least, _>(self, child),
            "service branch linked twice"
        );
        self.at_mut(parent).children = tree;
    }

    fn unlink(&mut self, parent: Id, child: Id) {
        let mut tree = self.at(parent).children;
        assert!(
            tree.remove::<Least, _>(self, child),
            "missing service branch"
        );
        self.at_mut(parent).children = tree;
    }

    pub fn activate(&mut self, node: NodeRef, path: &Path) {
        let mut id = self.locate(node, path);
        let account = self.at_mut(id);
        let mut active = account.active();
        account.local = account.local.max(account.floor);
        account.ready = true;
        while !active {
            let Some(parent) = self.at(id).parent else {
                break;
            };
            let group = self.at(parent);
            active = group.active();
            let service = self.at(id).branch.key.0.max(group.floor);
            self.at_mut(id).branch.key = (service, id);
            self.link(parent, id);
            id = parent;
        }
    }

    pub fn deactivate(&mut self, node: NodeRef) {
        let mut id = id_for(node);
        let local = self.at_mut(id);
        if local.generation != node.generation || !local.ready {
            return;
        }
        local.ready = false;
        while !self.at(id).active() {
            let Some(parent) = self.at(id).parent else {
                break;
            };
            self.unlink(parent, id);
            id = parent;
        }
    }

    // Local work gets one share beside each active child.
    fn winner(&self, id: Id) -> Option<Key> {
        let account = self.at(id);
        let local = account.ready.then_some((account.local, id));
        let child = account
            .children
            .first()
            .map(|first| self.at(first).branch.key);
        match (local, child) {
            (Some(a), Some(b)) => Some(a.min(b)),
            _ => local.or(child),
        }
    }

    pub fn next(&self) -> Option<NodeRef> {
        let mut id = self.root?;
        loop {
            let (_, winner) = self.winner(id)?;
            if winner == id {
                return Some(NodeRef {
                    node: u32::from(id),
                    generation: self.at(id).generation,
                });
            }
            id = winner;
        }
    }

    fn has_peer(&self, id: Id, payer: Id) -> bool {
        let account = self.at(id);
        (id != payer && account.ready)
            || account.children.first().is_some_and(|first| {
                first != payer || account.children.next::<Least, _>(self, first).is_some()
            })
    }

    // Unopposed work advances the floor without settling a payer's outstanding debt.
    fn advance(&mut self, id: Id, (charged, payer): Key, turn: u64) {
        let previous = self.at(id).floor;
        let mut floor = self
            .winner(id)
            .map_or(charged, |(service, _)| charged.min(service));
        let next = previous.saturating_add(turn);
        if floor > next && !self.has_peer(id, payer) {
            floor = next;
        }
        self.at_mut(id).floor = floor.max(previous);
    }

    // Lifetime usage includes departed descendants. Service floors never enter the bill.
    pub fn consumed(&self, node: NodeRef) -> u64 {
        let account = self.at(id_for(node));
        if account.generation == node.generation {
            account.consumed
        } else {
            0
        }
    }

    pub fn take_debt(&mut self, node: NodeRef, path: &Path) -> Option<Debt> {
        let account = self.at_mut(id_for(node));
        let local = if account.generation == node.generation && !account.ready {
            account.local.saturating_sub(account.floor)
        } else {
            0
        };
        account.local -= local;
        let mut debt = Debt {
            node,
            local,
            branches: [0; MAX_DEPTH as usize],
        };
        let mut child = node;
        for distance in 0..path.depth() {
            let Some(parent) = path.nearest(distance) else {
                unreachable!("the parent lies inside the path");
            };
            let id = id_for(child);
            let account = self.at(id);
            let group = self.at(id_for(parent));
            if account.generation == child.generation
                && account.parent == Some(id_for(parent))
                && group.generation == parent.generation
                && !account.active()
            {
                let offset = account.branch.key.0.saturating_sub(group.floor);
                self.at_mut(id).branch.key.0 -= offset;
                debt.branches[usize::from(distance)] = offset;
            }
            child = parent;
        }
        (debt.local != 0 || debt.branches.iter().any(|&service| service != 0)).then_some(debt)
    }

    // The destination already clamped these keys against its floors on activation.
    pub fn merge_debt(&mut self, debt: Debt) {
        let mut id = id_for(debt.node);
        let account = self.at_mut(id);
        if account.generation != debt.node.generation || !account.ready {
            return;
        }
        account.local = account.local.saturating_add(debt.local);
        for offset in debt.branches {
            let Some(parent) = self.at(id).parent else {
                break;
            };
            if offset != 0 {
                self.unlink(parent, id);
                let key = &mut self.at_mut(id).branch.key;
                key.0 = key.0.saturating_add(offset);
                self.link(parent, id);
            }
            id = parent;
        }
    }

    pub fn charge(&mut self, node: NodeRef, path: &Path, cost: u64) {
        let turn = cost.max(1);
        let mut id = self.locate(node, path);
        let account = self.at_mut(id);
        account.record(cost);
        let local = account.local.max(account.floor).saturating_add(turn);
        account.local = local;
        self.advance(id, (local, id), turn);
        while let Some(parent) = self.at(id).parent {
            let linked = self.at(id).active();
            if linked {
                self.unlink(parent, id);
            }
            let service = self
                .at(id)
                .branch
                .key
                .0
                .max(self.at(parent).floor)
                .saturating_add(turn);
            self.at_mut(id).branch.key = (service, id);
            if linked {
                self.link(parent, id);
            }
            self.at_mut(parent).record(cost);
            self.advance(parent, (service, id), turn);
            id = parent;
        }
    }
}

#[cfg(test)]
mod tests;
