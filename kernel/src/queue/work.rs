use core::sync::atomic::{AtomicBool, Ordering};

use image_authority::{Lookup, Read, Resolution};
use native_abi::limits::{PATH_BYTES, READ_BYTES};
use native_abi::ring::{Completion, Submission, flags, status};
use native_abi::{CONSOLE_BYTES, Rights, directory};
use service_tree::ServiceTree;
use world_tree::NodeRef;
use wost::arch::current::interrupt;
use wost::mm::pool::{self, FrameKind};
use wost::mm::slab::{Blank, Hold, ObjectPage};
use wost::sync::{Leaf, SpinLock};

use super::ring::buffer_bounds;
use super::{PendingKind, Process, Queue, QueueRef, WorkPhase, refuse, unresolved};
use crate::handle::SlotReservation;
use crate::object::ObjectRef;
use crate::policy::{self, Allowed, Derivation, Site};
use crate::thread::ThreadContext;
use crate::wait::WaitQueue;
use crate::world::{World, registry};
use crate::{rank, vfs};

const WORK_DEPTH: usize = 8;
const IMAGE_RIGHTS: Rights = Rights::READ
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

#[derive(Debug)]
struct Work {
    key: WorkKey,
    payload: WorkPayload,
}

#[derive(Debug)]
struct OpenRequest {
    resolve: Result<vfs::Resolve, vfs::Error>,
    held: Rights,
    reservation: SlotReservation,
}

#[derive(Debug)]
struct DirectoryRequest {
    directory: vfs::Directory,
    cursor: Option<[u32; 4]>,
    at: usize,
}

#[derive(Debug)]
struct ConsoleRequest {
    bytes: [u8; CONSOLE_BYTES],
    length: usize,
}

#[derive(Debug)]
enum WorkPayload {
    OpenAt(OpenRequest),
    Read(ReadRequest),
    ReadDirectory(DirectoryRequest),
    ImageOpen(Lookup<(SlotReservation, Allowed)>),
    ImageRead(Read<READ_BYTES>),
    WriteConsole(ConsoleRequest),
}

#[derive(Debug)]
struct ReadRequest {
    read: vfs::Read,
    at: usize,
    wanted: usize,
}

#[derive(Debug)]
struct WorkKey {
    queue: QueueRef,
    pending: usize,
    id: u64,
    payer: Hold<World>,
}

#[derive(Debug)]
struct WorkState {
    slots: [Option<Work>; WORK_DEPTH],
    head: usize,
    len: usize,
}

impl Blank for WorkState {
    const BLANK: Self = Self {
        slots: [const { None }; WORK_DEPTH],
        head: 0,
        len: 0,
    };
}

impl WorkState {
    fn index(&self, offset: usize) -> usize {
        (self.head + offset) % WORK_DEPTH
    }

    fn push(&mut self, work: Work) {
        let tail = self.index(self.len);
        assert!(self.slots[tail].is_none(), "occupied file work slot");
        self.slots[tail] = Some(work);
        self.len += 1;
    }

    fn release(&mut self, offset: usize) {
        assert!(
            self.slots[self.index(offset)].is_none(),
            "file work still queued"
        );
        if offset == 0 {
            self.head = self.index(1);
        } else {
            for i in offset..self.len - 1 {
                let to = self.index(i);
                self.slots[to] = self.slots[self.index(i + 1)].take();
            }
        }
        self.len -= 1;
    }
}

type Page = ObjectPage<WorkState, 1>;

fn contents(page: &mut Page) -> &mut WorkState {
    page.get_mut(0, 0)
        .unwrap_or_else(|| panic!("file work page lost its queue"))
}

pub(crate) struct FileQueue(SpinLock<rank::Reap, Option<Page>>);

impl FileQueue {
    pub(crate) const fn new() -> Self {
        Self(SpinLock::new(None))
    }

    pub(crate) fn assert_empty(&self) {
        assert!(
            self.0.lock_ranked().is_none(),
            "a world retired with queued file work"
        );
    }

    fn submit(
        &self,
        process: Process<'_, '_>,
        queue: &Queue,
        token: u32,
        payload: WorkPayload,
    ) -> Option<Completion> {
        let mut spare = None;
        let mut payer = None;
        let mut saved: Option<interrupt::InterruptState> = None;
        loop {
            let mut page = self.0.lock_ranked();
            if page.is_none() && spare.is_none() {
                drop(page);
                payer = None;
                if let Some(saved) = saved.take() {
                    saved.restore();
                }
                let Some(frame) = pool::earmark(process.context, process.world.arena(), 1)
                    .ok()
                    .and_then(|mut frames| frames.take(FrameKind::ArenaObject))
                else {
                    return Some(refuse(token, status::NO_ROOM));
                };
                let mut fresh = Page::open(frame, 0);
                assert!(
                    fresh.insert_blank().is_some(),
                    "a fresh file work page was full"
                );
                spare = Some(fresh);
                continue;
            }
            if payer.is_none() {
                drop(page);
                let off = interrupt::disable();
                payer = crate::thread::service_payer();
                if payer.is_none() {
                    off.restore();
                    return Some(refuse(token, status::DEAD));
                }
                saved = Some(off);
                continue;
            }
            if page.as_mut().is_some_and(|p| contents(p).len == WORK_DEPTH) {
                drop(page);
                if let Some(saved) = saved.take() {
                    saved.restore();
                }
                return Some(refuse(token, status::NO_ROOM));
            }
            let inserted = queue
                .pending
                .lock_leaf()
                .insert(token, PendingKind::FileWork(WorkPhase::Queued));
            let Some((pending, expected)) = inserted else {
                drop(page);
                if let Some(saved) = saved.take() {
                    saved.restore();
                }
                return Some(refuse(token, status::NO_ROOM));
            };
            if page.is_none() {
                *page = spare.take();
            }
            let state = contents(
                page.as_mut()
                    .unwrap_or_else(|| panic!("missing file work page")),
            );
            state.push(Work {
                key: WorkKey {
                    queue: process.here,
                    pending,
                    id: expected.id,
                    payer: payer.unwrap_or_else(|| unreachable!()),
                },
                payload,
            });
            if state.len == 1 {
                let front = state.slots[state.head]
                    .as_ref()
                    .unwrap_or_else(|| unreachable!());
                READY
                    .lock_leaf()
                    .join(process.world.node(), &front.key.payer);
                drop(page);
                if let Some(saved) = saved.take() {
                    saved.restore();
                }
                WORKER.wake_one();
            } else {
                drop(page);
                if let Some(saved) = saved.take() {
                    saved.restore();
                }
            }
            return None;
        }
    }

    fn release(&self, world: &World, select: impl FnOnce(&WorkState) -> Option<usize>) {
        let mut page = self.0.lock_ranked();
        let Some(state) = page.as_mut().map(contents) else {
            return;
        };
        let Some(offset) = select(state) else {
            return;
        };
        let work = state.slots[state.index(offset)].take();
        state.release(offset);
        if offset == 0 {
            let mut ready = READY.lock_leaf();
            ready.leave(world.node());
            if let Some(front) = state.slots[state.head].as_ref() {
                ready.join(world.node(), &front.key.payer);
            }
        }
        let empty = if state.len == 0 { page.take() } else { None };
        drop(page);
        drop(empty);
        drop(work);
    }
}

const CAPACITY: usize = pool::capacity() as usize;

#[derive(Clone, Copy)]
struct Owners {
    first: Option<NodeRef>,
    last: Option<NodeRef>,
}

#[derive(Clone, Copy)]
struct Owner {
    payer: Option<NodeRef>,
    previous: Option<NodeRef>,
    next: Option<NodeRef>,
}

struct Ready {
    tree: ServiceTree<CAPACITY>,
    groups: [Owners; CAPACITY],
    owners: [Owner; CAPACITY],
}

impl Ready {
    fn join(&mut self, owner: NodeRef, payer: &World) {
        let account = payer.node();
        let group = self.groups[account.node as usize];
        let entry = &mut self.owners[owner.node as usize];
        assert!(entry.payer.is_none(), "file owner already ready");
        *entry = Owner {
            payer: Some(account),
            previous: group.last,
            next: None,
        };
        if let Some(last) = group.last {
            self.owners[last.node as usize].next = Some(owner);
        } else {
            self.groups[account.node as usize].first = Some(owner);
            self.tree.activate(account, &payer.scheduler_path());
        }
        self.groups[account.node as usize].last = Some(owner);
    }

    fn leave(&mut self, owner: NodeRef) {
        let entry = &mut self.owners[owner.node as usize];
        let Some(payer) = entry.payer.take() else {
            panic!("file owner was not ready");
        };
        let (previous, next) = (entry.previous.take(), entry.next.take());
        if let Some(previous) = previous {
            self.owners[previous.node as usize].next = next;
        } else {
            self.groups[payer.node as usize].first = next;
        }
        if let Some(next) = next {
            self.owners[next.node as usize].previous = previous;
        } else {
            self.groups[payer.node as usize].last = previous;
        }
        if self.groups[payer.node as usize].first.is_none() {
            self.tree.deactivate(payer);
        }
    }

    fn next(&mut self) -> Option<(NodeRef, NodeRef)> {
        let payer = self.tree.next()?;
        let group = self.groups[payer.node as usize];
        let owner = group.first?;
        if let Some(next) = self.owners[owner.node as usize].next {
            self.groups[payer.node as usize].first = Some(next);
            self.owners[next.node as usize].previous = None;
            let last = group.last.unwrap_or_else(|| unreachable!());
            self.owners[last.node as usize].next = Some(owner);
            self.owners[owner.node as usize].previous = Some(last);
            self.owners[owner.node as usize].next = None;
            self.groups[payer.node as usize].last = Some(owner);
        }
        Some((payer, owner))
    }
}

static READY: SpinLock<Leaf, Ready> = SpinLock::new(Ready {
    tree: ServiceTree::EMPTY,
    groups: [Owners {
        first: None,
        last: None,
    }; CAPACITY],
    owners: [Owner {
        payer: None,
        previous: None,
        next: None,
    }; CAPACITY],
});
static WORKER: WaitQueue = WaitQueue::new();

pub(crate) fn charge_read(payer: &World, sectors: u64) {
    READY
        .lock_leaf()
        .tree
        .charge(payer.node(), &payer.scheduler_path(), sectors);
}

pub(super) fn consumed(node: NodeRef) -> u64 {
    READY.lock_leaf().tree.consumed(node)
}

pub(super) fn cancel(queue: QueueRef, pending: usize, id: u64) {
    if let Some(world) = registry::hold(queue.world) {
        world.files.release(&world, |state| {
            (0..state.len).find(|&i| {
                state.slots[state.index(i)].as_ref().is_some_and(|work| {
                    work.key.queue == queue && work.key.pending == pending && work.key.id == id
                })
            })
        });
    }
}

// The running turn owns the empty head slot until it completes or puts a continuation back.
fn take(world: &World, payer: NodeRef) -> Option<(Hold<Queue>, Work)> {
    let mut page = world.files.0.lock_ranked();
    let state = contents(page.as_mut()?);
    let front = &state.slots[state.head].as_ref()?.key;
    if front.payer.node() != payer {
        return None;
    }
    let queue = world.queues.hold(front.queue.queue)?;
    let mut pending = queue.pending.lock_leaf();
    let entry = pending.slots.get_mut(front.pending)?.as_mut()?;
    if entry.settling || entry.id != front.id || !entry.kind.is_queued_work() {
        return None;
    }
    entry.kind = PendingKind::FileWork(WorkPhase::Running);
    drop(pending);
    Some((queue, state.slots[state.head].take()?))
}

static WORKER_READY: AtomicBool = AtomicBool::new(false);

impl WorkKey {
    fn running<'a>(&self, pending: &'a mut super::PendingTable) -> &'a mut super::Pending {
        let Some(entry) = pending.slots.get_mut(self.pending).and_then(Option::as_mut) else {
            panic!("running file work lost its pending entry");
        };
        assert!(
            !entry.settling
                && entry.id == self.id
                && entry.kind == PendingKind::FileWork(WorkPhase::Running),
            "running file work no longer owns its operation"
        );
        entry
    }

    fn resume(self, world: &World, queue: &Queue, payload: WorkPayload) {
        let mut page = world.files.0.lock_ranked();
        let state = contents(
            page.as_mut()
                .unwrap_or_else(|| panic!("running file work lost its page")),
        );
        let mut pending = queue.pending.lock_leaf();
        self.running(&mut pending).kind = PendingKind::FileWork(WorkPhase::Queued);
        assert!(
            state.slots[state.head].is_none(),
            "running file work lost its turn"
        );
        state.slots[state.head] = Some(Work { key: self, payload });
    }

    fn finish(self, world: &World, queue: &Queue, status: u32, value: u64) {
        let entry = {
            let mut pending = queue.pending.lock_leaf();
            let entry = self.running(&mut pending);
            entry.settling = true;
            *entry
        };
        world.files.release(world, |state| {
            assert!(
                state.slots[state.head].is_none(),
                "running file work lost its turn"
            );
            Some(0)
        });
        queue.settle_pending(self.pending, entry, status, value);
        queue.served.fetch_add(1, Ordering::Release);
        queue.waiters.wake_from_outside();
    }
}

impl Queue {
    pub(super) fn image_open(
        &self,
        process: Process<'_, '_>,
        submission: Submission,
    ) -> Option<Completion> {
        let token = submission.token;
        let held = match process.table.resolve(process.context, submission.handle) {
            Ok((ObjectRef::ImageStore, rights)) if rights.contains(Rights::READ) => rights,
            Ok((ObjectRef::ImageStore, _)) => return Some(refuse(token, status::DENIED)),
            Ok(_) => return Some(refuse(token, status::BAD_HANDLE)),
            Err(error) => return Some(refuse(token, unresolved(error))),
        };
        let mut digest = [0; 32];
        if self.read_data(&submission, &mut digest) != Some(digest.len()) {
            return Some(refuse(token, status::BAD_BUFFER));
        }
        let derivation = Derivation {
            site: Site::Open,
            object: ObjectRef::StoredImage(digest),
            held,
            asked: IMAGE_RIGHTS,
            from: process.here.world,
        };
        let Some(allowed) = policy::derive(process.world, derivation) else {
            return Some(refuse(token, status::DENIED));
        };
        let Ok(reservation) = process.table_ref.reserve_slot() else {
            return Some(refuse(token, status::NO_HANDLE_SLOT));
        };
        process.world.files.submit(
            process,
            self,
            token,
            WorkPayload::ImageOpen(Lookup::new(digest, (reservation, allowed))),
        )
    }

    pub(super) fn image_read(
        &self,
        process: Process<'_, '_>,
        submission: Submission,
    ) -> Option<Completion> {
        let token = submission.token;
        let digest = match process.table.resolve(process.context, submission.handle) {
            Ok((ObjectRef::StoredImage(digest), rights)) if rights.contains(Rights::READ) => digest,
            Ok((ObjectRef::StoredImage(_), _)) => return Some(refuse(token, status::DENIED)),
            Ok(_) => return Some(refuse(token, status::BAD_HANDLE)),
            Err(error) => return Some(refuse(token, unresolved(error))),
        };
        let Some(buffer) = buffer_bounds(&submission) else {
            return Some(refuse(token, status::BAD_BUFFER));
        };
        let request = Read::new(digest, submission.offset, buffer);
        process
            .world
            .files
            .submit(process, self, token, WorkPayload::ImageRead(request))
    }

    pub(super) fn open_at(
        &self,
        process: Process<'_, '_>,
        submission: Submission,
    ) -> Option<Completion> {
        let token = submission.token;

        let Ok(reservation) = process.table_ref.reserve_slot() else {
            return Some(refuse(token, status::NO_HANDLE_SLOT));
        };
        let mut path = [0u8; PATH_BYTES];
        let Some(len) = self.read_data(&submission, &mut path) else {
            return Some(refuse(token, status::BAD_BUFFER));
        };

        let (object, held) = match process.table.resolve(process.context, submission.handle) {
            Ok(resolved) => resolved,
            Err(error) => return Some(refuse(token, unresolved(error))),
        };
        let Some(directory) = object.as_directory().copied() else {
            return Some(refuse(token, status::BAD_HANDLE));
        };
        if !held.contains(Rights::TRAVERSE) {
            return Some(refuse(token, status::DENIED));
        }

        let resolve = vfs::Resolve::new(directory, &path[..len]);
        process.world.files.submit(
            process,
            self,
            token,
            WorkPayload::OpenAt(OpenRequest {
                resolve,
                held,
                reservation,
            }),
        )
    }

    pub(super) fn read(
        &self,
        process: Process<'_, '_>,
        submission: Submission,
    ) -> Option<Completion> {
        let token = submission.token;

        let (object, held) = match process.table.resolve(process.context, submission.handle) {
            Ok(resolved) => resolved,
            Err(error) => return Some(refuse(token, unresolved(error))),
        };
        let Some(file) = object.as_file().copied() else {
            return Some(refuse(token, status::BAD_HANDLE));
        };
        if !held.contains(Rights::READ) {
            return Some(refuse(token, status::DENIED));
        }

        let Some(bounds) = buffer_bounds(&submission) else {
            return Some(refuse(token, status::BAD_BUFFER));
        };

        let wanted = (bounds.1).min(READ_BYTES);
        // An offset past every possible file reads nothing; a cast would wrap it inside the file.
        let offset = u32::try_from(submission.offset).unwrap_or(u32::MAX);
        let request = ReadRequest {
            read: vfs::Read::new(file, offset),
            at: bounds.0,
            wanted,
        };
        process
            .world
            .files
            .submit(process, self, token, WorkPayload::Read(request))
    }

    pub(super) fn read_directory(
        &self,
        process: Process<'_, '_>,
        submission: Submission,
    ) -> Option<Completion> {
        let token = submission.token;
        let (object, rights) = match process.table.resolve(process.context, submission.handle) {
            Ok(resolved) => resolved,
            Err(error) => return Some(refuse(token, unresolved(error))),
        };
        let Some(directory) = object.as_directory().copied() else {
            return Some(refuse(token, status::BAD_HANDLE));
        };
        if !rights.contains(Rights::ENUMERATE) {
            return Some(refuse(token, status::DENIED));
        }
        let Some((at, directory::BYTES)) = buffer_bounds(&submission) else {
            return Some(refuse(token, status::BAD_BUFFER));
        };
        let cursor = if submission.flags == flags::DIRECTORY_RESUME {
            let mut cookie = [0; directory::COOKIE_BYTES];
            let input = Submission {
                length: directory::COOKIE_BYTES as u32,
                ..submission
            };
            if self.read_data(&input, &mut cookie).is_none() {
                return Some(refuse(token, status::BAD_BUFFER));
            }
            let Some(cursor) = read_cookie(process.world, directory, &cookie) else {
                return Some(refuse(token, status::BAD_BUFFER));
            };
            Some(cursor)
        } else {
            None
        };
        process.world.files.submit(
            process,
            self,
            token,
            WorkPayload::ReadDirectory(DirectoryRequest {
                directory,
                cursor,
                at,
            }),
        )
    }

    pub(super) fn write_console(
        &self,
        process: Process<'_, '_>,
        submission: Submission,
    ) -> Option<Completion> {
        let token = submission.token;
        match process.table.resolve(process.context, submission.handle) {
            Ok((ObjectRef::Console, rights)) if rights.contains(Rights::WRITE) => {}
            Ok((ObjectRef::Console, _)) => {
                return Some(refuse(token, status::DENIED));
            }
            Ok(_) => return Some(refuse(token, status::BAD_HANDLE)),
            Err(error) => return Some(refuse(token, unresolved(error))),
        }
        let mut bytes = [0; CONSOLE_BYTES];
        let Some(length) = self.read_data(&submission, &mut bytes) else {
            return Some(refuse(token, status::BAD_BUFFER));
        };
        if core::str::from_utf8(&bytes[..length]).is_err() {
            return Some(refuse(token, status::BAD_BUFFER));
        }
        process.world.files.submit(
            process,
            self,
            token,
            WorkPayload::WriteConsole(ConsoleRequest { bytes, length }),
        )
    }
}

pub(crate) fn start_worker(context: &mut ThreadContext) {
    if !crate::reaper::start(context) {
        return;
    }
    match crate::thread::spawn(context, "service-worker", work_forever, 0) {
        Ok(_) => {
            WORKER_READY.store(true, Ordering::Release);
            crate::info!("kernel: service worker ready; {WORK_DEPTH} file slots per world");
        }
        Err(reason) => crate::warn!(
            "kernel: no service worker: {reason}; file operations and user launch are unavailable"
        ),
    }
}

pub(crate) fn worker_is_ready() -> bool {
    WORKER_READY.load(Ordering::Acquire)
}

pub(crate) fn request_reports() {
    WORKER.wake_one();
}

fn work_forever(context: &mut ThreadContext, _: usize) {
    loop {
        crate::thread::report();
        let next = READY.lock_leaf().next();
        if let Some((payer, owner)) = next {
            if let Some(world) = registry::hold(owner)
                && let Some((queue, work)) = take(&world, payer)
            {
                let payer = work.key.payer.clone();
                crate::thread::serve_world(context, &payer, |context| {
                    service(context, &world, &queue, work);
                });
            } else {
                crate::thread::yield_now(context);
            }
            continue;
        }
        WORKER.wait_unless(context, || {
            READY.lock_leaf().tree.next().is_some() || crate::thread::reports_pending()
        });
    }
}

fn service(context: &mut ThreadContext, world: &World, queue: &Queue, Work { key, payload }: Work) {
    let before = crate::thread::read_sectors();
    // Account once, before either continuation or completion becomes visible to another CPU.
    let charged = || {
        let sectors = crate::thread::read_sectors().wrapping_sub(before);
        charge_read(&key.payer, sectors);
        key
    };
    let (status, value) = match payload {
        WorkPayload::Read(mut request) => {
            let mut scratch = [0u8; READ_BYTES];
            match request.read.step(&mut scratch[..request.wanted]) {
                Ok(None) => return charged().resume(world, queue, WorkPayload::Read(request)),
                Ok(Some(read)) => {
                    assert!(
                        queue.write_data(request.at, &scratch[..read]),
                        "a read bounded at admission did not fit the data area"
                    );
                    (status::OK, read as u64)
                }
                Err(_) => (status::IO, 0),
            }
        }
        WorkPayload::ReadDirectory(request) => serve_directory(queue, request),
        WorkPayload::ImageOpen(lookup) => match crate::nvme::lookup_image(lookup) {
            Resolution::Install {
                reservation: (slot, allowed),
                digest,
            } => match slot.install(context, ObjectRef::StoredImage(digest), allowed) {
                Ok(handle) => (status::OK, handle),
                Err(_) => (status::DENIED, 0),
            },
            Resolution::Release { reservation, error } => {
                drop(reservation);
                match error {
                    image_store::Error::NotFound => (status::NOT_FOUND, 0),
                    _ => (status::IO, 0),
                }
            }
        },
        WorkPayload::ImageRead(request) => {
            let mut scratch = [0; READ_BYTES];
            match crate::nvme::read_image(request, &mut scratch) {
                Ok((at, bytes)) => {
                    assert!(
                        queue.write_data(at, bytes),
                        "bounded image read escaped the data area"
                    );
                    (status::OK, bytes.len() as u64)
                }
                Err(_) => (status::IO, 0),
            }
        }
        WorkPayload::WriteConsole(request) => {
            match core::str::from_utf8(&request.bytes[..request.length]) {
                Ok(text) if crate::dev::write_console(text) => (status::OK, request.length as u64),
                Ok(_) => (status::UNAVAILABLE, 0),
                Err(_) => (status::BAD_BUFFER, 0),
            }
        }

        WorkPayload::OpenAt(mut request) => {
            let step = request
                .resolve
                .as_mut()
                .map_err(|error| *error)
                .and_then(vfs::Resolve::step);
            let node = match step {
                Ok(Some(node)) => node,
                Ok(None) => return charged().resume(world, queue, WorkPayload::OpenAt(request)),
                Err(error) => {
                    drop(request);
                    let status = match error {
                        vfs::Error::Path(_) => status::BAD_PATH,
                        vfs::Error::NotADirectory | vfs::Error::NotFound => status::NO_ENTRY,
                        vfs::Error::Backend(_) | vfs::Error::NoVolume => status::IO,
                    };
                    return charged().finish(world, queue, status, 0);
                }
            };
            let OpenRequest {
                held, reservation, ..
            } = request;
            let (produced, offered) = match node {
                vfs::Node::File(file) => (
                    crate::object::file(file),
                    held.intersection(Rights::UNIVERSAL).union(Rights::READ),
                ),
                vfs::Node::Directory(directory) => (crate::object::directory(directory), held),
                vfs::Node::Device(_) => {
                    drop(reservation);
                    return charged().finish(world, queue, status::DENIED, 0);
                }
            };
            let derivation = Derivation {
                site: Site::Open,
                object: produced,
                held,
                asked: offered,
                from: world.node(),
            };
            let installed = policy::derive(world, derivation)
                .and_then(|allowed| reservation.install(context, produced, allowed).ok());
            installed.map_or((status::DENIED, 0), |handle| (status::OK, handle))
        }
    };

    charged().finish(world, queue, status, value);
}

fn read_cookie(
    world: &World,
    directory: vfs::Directory,
    cookie: &[u8; directory::COOKIE_BYTES],
) -> Option<[u32; 4]> {
    let (cursor, tag) = cookie.split_at(directory::CURSOR_BYTES);
    let cursor: &[u8; directory::CURSOR_BYTES] = cursor.try_into().ok()?;
    let wanted = world.directory_tag(directory.scope(), cursor);
    let differences = tag
        .iter()
        .zip(wanted)
        .fold(0, |bits, (left, right)| bits | (*left ^ right));
    if differences != 0 {
        return None;
    }
    let mut words = [0; 4];
    for (word, bytes) in words.iter_mut().zip(cursor.chunks_exact(4)) {
        *word = u32::from_le_bytes(bytes.try_into().ok()?);
    }
    Some(words)
}

fn serve_directory(queue: &Queue, request: DirectoryRequest) -> (u32, u64) {
    let Ok(mut page) = vfs::directory_page(request.directory, request.cursor) else {
        return (status::IO, 0);
    };
    if let Some(words) = page.next {
        let Some(world) = registry::hold(queue.world) else {
            return (status::DEAD, 0);
        };
        let mut cursor = [0; directory::CURSOR_BYTES];
        for (bytes, word) in cursor.chunks_exact_mut(4).zip(words) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        let tag = world.directory_tag(request.directory.scope(), &cursor);
        page.bytes[..directory::CURSOR_BYTES].copy_from_slice(&cursor);
        page.bytes[directory::CURSOR_BYTES..directory::COOKIE_BYTES].copy_from_slice(&tag);
    }
    assert!(
        queue.write_data(request.at, &page.bytes[..page.len]),
        "partial directory page escaped its buffer"
    );
    (status::OK, page.len as u64)
}
