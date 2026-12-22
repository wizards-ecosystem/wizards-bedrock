use world_tree::{
    Admission, Creation, CreationEvent, CreationRefusal, CreationStep, Limits, NodeRef, Path,
};
use wost::mm::pool::{self, ArenaId, ColourMask, Refused};

use wost::arch::current::cpu::CounterAccess;

use super::{Donation, Time, World, WorldKey, registry, teardown};
use crate::extension::Policy;
use crate::thread::ThreadContext;
use crate::trace::{self, Kind};
use crate::{random, timepage};

// What a parent gives a child: frames of each colour in the mask (0 for the parent's), limits,
// a precision (0 for the parent's) on the root's ladder, counter access no wider than its own and
// pages of its code quota.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Request {
    pub(crate) per_colour: u32,
    pub(crate) mask: u64,
    pub(crate) limits: Limits,
    pub(crate) time: Time,
    pub(crate) code_pages: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Refusal {
    NoMemory,
    Limit,
    Denied,
    Dead,
    NoQuota,
}

// Pages taken from the parent's code quota, given back unless the child is published. The end of a
// published child gives them back.
struct CodeGrant {
    parent: NodeRef,
    pages: u32,
}

impl CodeGrant {
    fn take(parent: &World, pages: u32) -> Result<Self, Refusal> {
        parent.code.debit(pages).map_err(|_| Refusal::NoQuota)?;
        Ok(Self {
            parent: parent.node(),
            pages,
        })
    }
}

impl Drop for CodeGrant {
    fn drop(&mut self) {
        if let Some(parent) = registry::hold(self.parent) {
            parent.code.credit(self.pages);
        }
    }
}

impl From<CreationRefusal> for Refusal {
    fn from(refusal: CreationRefusal) -> Self {
        match refusal {
            CreationRefusal::Budget => Self::Limit,
            CreationRefusal::NoMemory => Self::NoMemory,
            CreationRefusal::Dead => Self::Dead,
        }
    }
}

struct Child<'key> {
    parent: NodeRef,
    path: Path,
    mask: ColourMask,
    time: Time,
    policy: Option<Policy>,
    request: Request,
    key: Option<&'key [u8; 32]>,
    arena: Option<ArenaId>,
    node: Option<NodeRef>,
}

// The child enters every ancestor's descendants or none, and is published only while all live.
pub(crate) fn create(
    context: &mut ThreadContext,
    parent: NodeRef,
    request: Request,
) -> Result<NodeRef, Refusal> {
    create_keyed(context, parent, request, None)
}

// Every world draws its own key but a replay, which takes the one its log names. The key only
// scatters handle values and addresses inside the world, so a second world with it opens nothing.
pub(super) fn create_keyed(
    context: &mut ThreadContext,
    parent: NodeRef,
    request: Request,
    key: Option<&[u8; 32]>,
) -> Result<NodeRef, Refusal> {
    let (path, mask, time, policy, mut code) = {
        let world = registry::pin(parent, Admission::Live).ok_or(Refusal::Dead)?;
        let path = world.path.child(parent).map_err(|_| Refusal::Limit)?;
        let mask = match request.mask {
            0 => world.colours(),
            bits => pool::colour_mask(bits).ok_or(Refusal::Limit)?,
        };
        let coarsest = registry::clock(parent).ok_or(Refusal::Dead)?.precision_ns();
        let precision_ns = match request.time.precision_ns {
            0 => coarsest,
            precision if precision < coarsest || !timepage::is_ladder_precision(precision) => {
                return Err(Refusal::Limit);
            }
            precision => precision,
        };
        if request.time.counter == CounterAccess::Raw && world.counter != CounterAccess::Raw {
            return Err(Refusal::Denied);
        }
        let time = Time {
            precision_ns,
            counter: request.time.counter,
            recording: request.time.recording,
        };
        let policy = world
            .policy()
            .map(Policy::share)
            .transpose()
            .map_err(|_| Refusal::Limit)?;
        let code = CodeGrant::take(&world, request.code_pages)?;
        (path, mask, time, policy, code)
    };
    let Some(mut creation) = Creation::new(&path) else {
        panic!("a child path is never the root path");
    };
    let mut child = Child {
        parent,
        path,
        mask,
        time,
        policy,
        request,
        key,
        arena: None,
        node: None,
    };
    loop {
        let event = match creation.step() {
            CreationStep::Debit => child.debit(context),
            CreationStep::Build => child.build(context),
            CreationStep::Insert(distance) => child.insert(distance),
            CreationStep::Publish => {
                if registry::publish(child.node()) {
                    CreationEvent::Done
                } else {
                    CreationEvent::Halted(CreationRefusal::Dead)
                }
            }
            CreationStep::Remove(distance, _) => child.remove(distance),
            CreationStep::Credit(_) => child.credit(),
            CreationStep::Dissolve(_) => child.dissolve(),
            CreationStep::Refused(cause) | CreationStep::Unwound(cause) => {
                return Err(cause.into());
            }
            CreationStep::Published => {
                code.pages = 0;
                trace::record(
                    Kind::WorldCreated,
                    child.node().node.into(),
                    parent.node.into(),
                );
                return Ok(child.node());
            }
        };
        let Ok(next) = creation.next(event) else {
            panic!("world creation took an event its step does not admit");
        };
        creation = next;
    }
}

impl Child<'_> {
    fn node(&self) -> NodeRef {
        self.node
            .unwrap_or_else(|| panic!("a world creation used its node before building it"))
    }

    fn ancestor(&self, distance: u8) -> NodeRef {
        self.path
            .nearest(distance)
            .unwrap_or_else(|| panic!("a world creation reached past its path"))
    }

    // The budgets go back if the donation is refused, so a refusal leaves the parent as it was.
    fn debit(&mut self, context: &mut ThreadContext) -> CreationEvent {
        let Some(parent) = registry::pin(self.parent, Admission::Live) else {
            return CreationEvent::Halted(CreationRefusal::Dead);
        };
        {
            let mut life = parent.life.lock_leaf();
            if !life.barrier.admits() {
                return CreationEvent::Halted(CreationRefusal::Budget);
            }
            match life.budgets.debit_child(self.request.limits) {
                Ok(budgets) => life.budgets = budgets,
                Err(_) => return CreationEvent::Halted(CreationRefusal::Budget),
            }
        }
        match pool::donate(context, parent.arena, self.mask, self.request.per_colour) {
            Ok(arena) => {
                self.arena = Some(arena);
                CreationEvent::Done
            }
            Err(refused) => {
                credit(&parent, self.request.limits);
                CreationEvent::Halted(match refused {
                    Refused::NoMemory | Refused::NoNode => CreationRefusal::NoMemory,
                    Refused::Mask => CreationRefusal::Budget,
                    Refused::Stale | Refused::Busy | Refused::Twice => CreationRefusal::Dead,
                })
            }
        }
    }

    fn build(&mut self, context: &mut ThreadContext) -> CreationEvent {
        let Some(arena) = self.arena else {
            panic!("a world was built before its arena was donated");
        };
        let mut key = WorldKey(self.key.copied().unwrap_or([0; 32]));
        if self.key.is_none()
            && let Err(reason) = random::fill(&mut key.0)
        {
            panic!("a world was created before the generator was ready: {reason}");
        }
        match registry::prepare(
            context,
            arena,
            &key,
            self.path,
            Some(Donation {
                mask: self.mask,
                per_colour: self.request.per_colour,
                code_pages: self.request.code_pages,
            }),
            self.request.limits,
            self.time,
        ) {
            Ok(node) => {
                self.node = Some(node);
                if let Some(policy) = self.policy.take()
                    && registry::police(node, policy).is_err()
                {
                    panic!("an unpublished world was held before it took its policy");
                }
                CreationEvent::Done
            }
            Err(_) => CreationEvent::Halted(CreationRefusal::NoMemory),
        }
    }

    fn insert(&self, distance: u8) -> CreationEvent {
        let Some(ancestor) = registry::pin(self.ancestor(distance), Admission::Teardown) else {
            return CreationEvent::Halted(CreationRefusal::Dead);
        };
        let mut life = ancestor.life.lock_leaf();
        match life.descendants.insert(ancestor.state(), self.node().node) {
            Ok(()) => CreationEvent::Done,
            Err(world_tree::DescendantRefusal::Frozen) => {
                CreationEvent::Halted(CreationRefusal::Dead)
            }
            Err(refusal) => panic!("a budgeted child could not join its ancestor: {refusal}"),
        }
    }

    fn remove(&self, distance: u8) -> CreationEvent {
        if let Some(ancestor) = registry::pin(self.ancestor(distance), Admission::Teardown) {
            let removed = ancestor
                .life
                .lock_leaf()
                .descendants
                .remove(self.node().node);
            assert!(
                removed.is_ok(),
                "an unwinding child was missing from its ancestor"
            );
        }
        CreationEvent::Done
    }

    fn credit(&self) -> CreationEvent {
        credit_nearest(&self.path, self.request.limits);
        CreationEvent::Done
    }

    fn dissolve(&mut self) -> CreationEvent {
        if let Some(node) = self.node {
            if !registry::withdraw(node) {
                return CreationEvent::Pending;
            }
            self.node = None;
        }
        let Some(arena) = self.arena else {
            panic!("a world creation dissolved an arena it never had");
        };
        match teardown::dissolve(&self.path, arena) {
            world_tree::Progress::Done => CreationEvent::Done,
            world_tree::Progress::Pending => CreationEvent::Pending,
        }
    }
}

// The nearest ancestor still holding a set takes the share; the root always can.
pub(super) fn credit_nearest(path: &Path, limits: Limits) {
    for distance in 0..path.depth() {
        if let Some(ancestor) = path
            .nearest(distance)
            .and_then(|ancestor| registry::pin(ancestor, Admission::Teardown))
        {
            credit(&ancestor, limits);
            return;
        }
    }
}

fn credit(parent: &World, limits: Limits) {
    let mut life = parent.life.lock_leaf();
    match life.budgets.credit_child(limits) {
        Ok(budgets) => life.budgets = budgets,
        Err(refusal) => panic!("a parent was credited a child it never debited: {refusal}"),
    }
}
