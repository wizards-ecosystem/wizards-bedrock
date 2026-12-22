use native_abi::Rights;
use world_tree::{NodeRef, WorldState};
use wost::arch::current::paging::{AddressSpace, UserAccess};
use wost::mm::pool::{self as frames, Earmark};
use wost::mm::slab::Hold;

use super::{Objects, ObservationRef, ProcessRef};
use crate::channel::{self, Endpoint, Peer};
use crate::handle::{Table, TableRef};
use crate::interrupts::UserIsolation;
use crate::object::ObjectRef;
use crate::policy::{self, Allowed, Derivation, Site};
use crate::queue::{QueueRef, SharedQueue};
use crate::space::{Mapping, Page, Space, Target};
use crate::thread::{self, ThreadContext};
use crate::user::{ENTRY_STACK_BYTES, Launch};
use crate::world::{self, MappingPermit, ObservationPool, ProcessPool, TablePool, World, registry};

// Where the first thread starts and what it is handed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Begin {
    pub(crate) entry: u64,
    pub(crate) stack: u64,
    pub(crate) argument: u64,
    pub(crate) operand: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Refusal {
    // The start is not executable, the stack has no room for the entry block, the space holds a
    // record no process can carry, or the target's policy refuses the bootstrap endpoint.
    Denied,
    NoMemory,
    NoQuota,
    NoAddress,
    // The world is not live, or ring 3 is closed.
    Dead,
    Busy,
    // A world limit: no handle for the bootstrap endpoint, or no thread.
    Limit,
}

// The spawner's world, which observes the process and pays for its observation.
struct Spawner {
    node: NodeRef,
    world: Hold<World>,
    earmark: Earmark,
}

// A process in `target` from the staged space in `seat`, of `spawner`'s world, started at `begin`
// with `bootstrap`, an endpoint of the spawner's world, as its first handle with the rights given.
// Into the spawner's own world the space itself is bound and leaves the seat; into a descendant it
// is copied and stays. Every check and earmark comes before anything is built, and a refusal leaves the space in
// the seat as it came, with the endpoint untouched. On success the endpoint's reference is the new
// table's.
pub(crate) fn spawn(
    context: &mut ThreadContext,
    (spawner, target): (NodeRef, NodeRef),
    home_permit: &MappingPermit<'_>,
    seat: &mut Option<Space>,
    begin: Begin,
    (bootstrap, rights): (Peer, Rights),
) -> Result<ObservationRef, Refusal> {
    let isolated = match crate::interrupts::user_isolation() {
        UserIsolation::Closed => return Err(Refusal::Dead),
        UserIsolation::Shared => false,
        UserIsolation::Paired => true,
    };
    let home = registry::hold(spawner).ok_or(Refusal::Dead)?;
    assert!(
        home_permit.belongs_to(spawner),
        "a spawn lent its staged space without its permit"
    );
    let staged = seat.as_mut().ok_or(Refusal::Dead)?;
    if !staged.is_stageable(3)
        || !staged.admits_start(&home, begin.entry, begin.stack, ENTRY_STACK_BYTES)
    {
        return Err(Refusal::Denied);
    }
    let world = world::spawning(target)?;
    let derivation = Derivation {
        site: Site::Spawn,
        object: ObjectRef::Endpoint(bootstrap.endpoint),
        held: rights,
        asked: rights,
        from: bootstrap.world,
    };
    let allowed = policy::derive(&world, derivation).ok_or(Refusal::Denied)?;
    let bootstrap = (bootstrap, allowed);
    let target_permit = if target != spawner {
        Some(world.mapping_read(context).ok_or(Refusal::Dead)?)
    } else {
        None
    };
    let permit = target_permit.as_ref().unwrap_or(home_permit);
    if world.handles() == 0 {
        return Err(Refusal::Limit);
    }
    let earmark =
        ObservationPool::earmark(context, home.arena(), 1).map_err(|_| Refusal::NoMemory)?;
    let spawner = Spawner {
        node: spawner,
        world: home,
        earmark,
    };
    if target == spawner.node {
        if staged.has_template() {
            return Err(Refusal::Denied);
        }
        let placement = staged.placement_cursor();
        let frames = frames_for(&world, isolated, 0, false).ok_or(Refusal::NoMemory)?;
        let earmark =
            frames::earmark(context, world.arena(), frames).map_err(|_| Refusal::NoMemory)?;
        let thread = thread::reserve(context, target).map_err(thread_refusal)?;
        return build(
            context,
            (&world, target),
            permit,
            seat,
            (earmark, spawner, thread),
            begin,
            bootstrap,
        )
        .map_err(|(refusal, released)| {
            if let Some(space) = seat.as_mut() {
                space.unshare(context, placement);
                if let Some(released) = released
                    && space.address().unbind(released).is_err()
                {
                    panic!("a refused spawn's binding did not return to its space");
                }
            }
            refusal
        });
    }
    let mut plan = staged
        .plan_copy(context, (&spawner.world, &world))
        .ok_or(Refusal::NoMemory)?;
    let frames = frames_for(&world, isolated, plan.frames, true).ok_or(Refusal::NoMemory)?;
    let mut earmark =
        frames::earmark(context, world.arena(), frames).map_err(|_| Refusal::NoMemory)?;
    if !debit(plan.charges()) {
        return Err(Refusal::NoQuota);
    }
    let thread = thread::reserve(context, target).map_err(|reason| {
        credit(plan.charges());
        thread_refusal(reason)
    })?;
    let address = if isolated {
        AddressSpace::for_user_isolated(&mut earmark)
    } else {
        AddressSpace::for_user(&mut earmark)
    };
    let Ok(address) = address else {
        credit(plan.charges());
        return Err(Refusal::NoMemory);
    };
    // From here each copy's quota goes back when the copy does.
    let copied = staged.copy_into(
        context,
        (&spawner.world, &world),
        &mut earmark,
        address,
        &mut plan,
    );
    let mut copy = Some(copied.map_err(|_| Refusal::NoMemory)?);
    build(
        context,
        (&world, target),
        permit,
        &mut copy,
        (earmark, spawner, thread),
        begin,
        bootstrap,
    )
    .map_err(|(refusal, released)| {
        if let Some(copy) = copy {
            dismantle(context, &world, copy, released);
        }
        refusal
    })
}

// The space's ring, buffer 0 and time page, its table, ring, process and the bootstrap endpoint's
// new home, beside the copy's objects and tables when there is a copy.
fn frames_for(world: &World, isolated: bool, copy: u32, copied: bool) -> Option<u32> {
    let shared = u32::try_from(3 * x86_paging::tables_for(1)).ok()?;
    let space = if copied {
        Space::frames_for().checked_add(AddressSpace::user_root_tables(isolated)?)?
    } else {
        0
    };
    TablePool::frames_for(1)?
        .checked_add(Table::frames_for(world.handles()))?
        .checked_add(QueueRef::frames_for()?)?
        .checked_add(ProcessPool::frames_for(1)?)?
        .checked_add(Endpoint::frames_for(1)?)?
        .checked_add(shared)?
        .checked_add(space)?
        .checked_add(copy)
}

// Every sealed executable copy is charged where its original was, or none is.
fn debit(charges: impl Iterator<Item = (NodeRef, u32)> + Clone) -> bool {
    for (at, (world, pages)) in charges.clone().enumerate() {
        let debited = registry::hold(world).is_some_and(|world| world.code.debit(pages).is_ok());
        if !debited {
            credit(charges.take(at));
            return false;
        }
    }
    true
}

fn credit(charges: impl Iterator<Item = (NodeRef, u32)>) {
    for (world, pages) in charges {
        if let Some(world) = registry::hold(world) {
            world.code.credit(pages);
        }
    }
}

// A copy no process took: its records and tables go back to the target world.
pub(super) fn dismantle(
    context: &mut ThreadContext,
    world: &World,
    mut copy: Space,
    released: Option<wost::arch::current::task::Released>,
) {
    copy.clear(context, world);
    if let Err(reason) = copy.address().reclaim(released) {
        panic!("a refused spawn's copy refused its table cleanup: {reason}");
    }
}

type Refused = (Refusal, Option<wost::arch::current::task::Released>);

const fn thread_refusal(reason: thread::SpawnError) -> Refusal {
    match reason {
        thread::SpawnError::Limit => Refusal::Limit,
        thread::SpawnError::Arrangement => Refusal::Dead,
        _ => Refusal::NoMemory,
    }
}

// Builds from the earmark; the only refusals left are a world turning dying, no address for the
// shared pages, and a thread that cannot start, and each leaves the space in its seat.
fn build(
    context: &mut ThreadContext,
    (world, world_ref): (&World, NodeRef),
    permit: &MappingPermit<'_>,
    seat: &mut Option<Space>,
    (mut earmark, mut spawner, reservation): (Earmark, Spawner, thread::Reservation),
    begin: Begin,
    (bootstrap, allowed): (Peer, Allowed),
) -> Result<ObservationRef, Refused> {
    let Some(space) = seat.as_mut() else {
        return Err((Refusal::Dead, None));
    };
    let Some(time_page) = registry::clock(world_ref).and_then(crate::timepage::WorldClock::frame)
    else {
        return Err((Refusal::Dead, None));
    };
    let Some(shared) = SharedQueue::new(&mut earmark) else {
        return Err((Refusal::NoMemory, None));
    };
    let (ring_page, data_page) = shared.frames();
    let mut places = [0; 3];
    for ((page, access, frame), at) in [
        (Page::Ring, UserAccess::Write, ring_page),
        (Page::Data, UserAccess::Write, data_page),
        (Page::Time, UserAccess::Read, time_page),
    ]
    .into_iter()
    .zip(&mut places)
    {
        let mapping = Mapping {
            access,
            target: Target::Shared(page),
        };
        let Some(placed) = space.place(world, 1, 0, mapping) else {
            return Err((Refusal::NoAddress, None));
        };
        if space.share(&mut earmark, placed, frame).is_err() {
            return Err((Refusal::NoMemory, None));
        }
        *at = placed;
    }
    let [ring, data, time] = places;
    let root = space.address().root();
    // The world's teardown waits for this spawn, so a kill after this check meets its thread.
    if registry::state(world_ref) != Some(WorldState::Live) {
        return Err((Refusal::Dead, None));
    }
    let binding = match space.address().bind() {
        Ok(binding) => binding.with_counter(world.counter()),
        Err(_) => return Err((Refusal::NoMemory, None)),
    };
    let objects = Objects {
        ring: QueueRef::create(&mut earmark, world_ref, world, shared),
        table: TableRef::create(&mut earmark, world_ref, world),
    };
    let launch = Launch {
        entry: begin.entry,
        stack: begin.stack,
        argument: begin.argument,
        operand: begin.operand,
        bootstrap_handle: 0,
        which: begin.argument,
        root,
        ring,
        data,
        time,
    };
    let observation = ObservationRef::create(&mut spawner.earmark, spawner.node, &spawner.world);
    let process = ProcessRef::create(
        &mut earmark,
        world_ref,
        world,
        launch,
        observation.observer(),
        objects,
    );
    // The endpoint moves and the space is installed only once the thread exists, so a thread that
    // cannot start leaves both where they were.
    let arrange = |context: &mut ThreadContext| {
        let Some((_, held)) = process.hold() else {
            return false;
        };
        let placed = if bootstrap.world == world_ref {
            Some(bootstrap.endpoint)
        } else {
            channel::rehome(&mut earmark, world, bootstrap)
        };
        let Some(endpoint) = placed else {
            return false;
        };
        let Some((_, table)) = held.objects().table.hold() else {
            panic!("a process lost its table before its first thread ran");
        };
        let object = ObjectRef::Endpoint(endpoint);
        let Ok(handle) = table.insert(context, object, allowed) else {
            panic!("a fresh table refused its first entry");
        };
        let Some(space) = seat.take() else {
            return false;
        };
        held.commit(permit, space, handle);
        process.record_start();
        true
    };
    let spawned = thread::spawn_in_space(
        context,
        "user",
        crate::user::cross,
        binding,
        (process, None, None),
        Some(reservation),
        arrange,
    );
    match spawned {
        Ok(_) => Ok(observation),
        Err(failure) => {
            assert!(process.destroy(), "a process that never ran was borrowed");
            drop(observation);
            assert!(
                seat.is_some(),
                "a thread that never started kept its process's space"
            );
            Err((thread_refusal(failure.reason), Some(failure.authority)))
        }
    }
}
