use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use native_abi::limits::{PATH_BYTES, READ_BYTES};
use native_abi::ring::{Completion, Submission, flags, status};
use native_abi::{CONSOLE_BYTES, Rights, directory};
use wost::mm::pool::{self, FrameKind};
use wost::mm::slab::{Blank, ObjectPage};
use wost::sync::SpinLock;

use super::ring::buffer_bounds;
use super::{PendingKind, Process, Queue, QueueRef, WorkPhase, refuse, unresolved};
use crate::handle::SlotReservation;
use crate::thread::ThreadContext;
use crate::time::{self, NANOSECONDS_PER_MS};
use crate::wait::WaitQueue;
use crate::world::{World, registry};
use crate::{rank, vfs};

const WORK_DEPTH: usize = 8;

#[derive(Debug)]
struct Work {
    key: WorkKey,
    payload: WorkPayload,
}

#[derive(Debug)]
struct OpenRequest {
    directory: vfs::Directory,
    held: Rights,
    path: [u8; PATH_BYTES],
    len: usize,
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
        loop {
            let mut page = self.0.lock_ranked();
            if page.is_none() && spare.is_none() {
                drop(page);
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
            if page.as_mut().is_some_and(|p| contents(p).len == WORK_DEPTH) {
                return Some(refuse(token, status::NO_ROOM));
            }
            let Some((pending, expected)) = queue
                .pending
                .lock_leaf()
                .insert(token, PendingKind::FileWork(WorkPhase::Queued))
            else {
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
                },
                payload,
            });
            if state.len == 1 {
                let (word, bit) = ready_bit(process.world);
                word.fetch_or(bit, Ordering::Release);
                drop(page);
                WORKER.wake_one();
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
        let empty = if state.len == 0 {
            let (word, bit) = ready_bit(world);
            word.fetch_and(!bit, Ordering::Release);
            page.take()
        } else {
            None
        };
        drop(page);
        drop(empty);
        drop(work);
    }
}

const WORDS: usize = pool::capacity().div_ceil(u64::BITS) as usize;
static READY: [AtomicU64; WORDS] = [const { AtomicU64::new(0) }; WORDS];
static WORKER: WaitQueue = WaitQueue::new();

fn ready_bit(world: &World) -> (&'static AtomicU64, u64) {
    let slot = world.node().node as usize;
    (&READY[slot / 64], 1 << (slot % 64))
}

fn ready_worlds() -> impl Iterator<Item = usize> {
    READY.iter().enumerate().flat_map(|(group, word)| {
        let mut bits = word.load(Ordering::Acquire);
        core::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let bit = bits.trailing_zeros();
            bits &= bits - 1;
            Some(group * 64 + bit as usize)
        })
    })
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
fn take(world: &World) -> Option<(wost::mm::slab::Hold<Queue>, Work)> {
    let mut page = world.files.0.lock_ranked();
    let state = contents(page.as_mut()?);
    let front = &state.slots[state.head].as_ref()?.key;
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

static REAP_REQUESTED: AtomicBool = AtomicBool::new(false);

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

    fn resume(self, world: &World, queue: &Queue, request: ReadRequest) {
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
        state.slots[state.head] = Some(Work {
            key: self,
            payload: WorkPayload::Read(request),
        });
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
        queue.wake_from_outside();
    }
}

impl Queue {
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

        process.world.files.submit(
            process,
            self,
            token,
            WorkPayload::OpenAt(OpenRequest {
                directory,
                held,
                path,
                len,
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
            Ok((crate::object::ObjectRef::Console, rights)) if rights.contains(Rights::WRITE) => {}
            Ok((crate::object::ObjectRef::Console, _)) => {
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

pub(crate) fn request_reap() {
    if !REAP_REQUESTED.swap(true, Ordering::Release) {
        WORKER.wake_one();
    }
}

pub(crate) fn request_reports() {
    WORKER.wake_one();
}

fn work_forever(context: &mut ThreadContext, _: usize) {
    let mut retry_reap = false;
    loop {
        crate::thread::report();
        if REAP_REQUESTED.swap(false, Ordering::Acquire) || retry_reap {
            retry_reap = crate::reaper::run(context);
        }
        let mut progress = false;
        for slot in ready_worlds() {
            if let Some(world) = registry::hold(registry::occupant(slot))
                && let Some((queue, work)) = take(&world)
            {
                service(context, &world, &queue, work);
                progress = true;
            }
            if REAP_REQUESTED.swap(false, Ordering::Acquire) {
                retry_reap = crate::reaper::run(context);
            }
        }
        if ready_worlds().next().is_some() {
            if !progress {
                crate::thread::yield_now(context);
            }
            continue;
        }
        if retry_reap && !time::is_calibrated() {
            crate::thread::yield_now(context);
            continue;
        }
        let until = retry_reap.then(|| time::now_ns().saturating_add(NANOSECONDS_PER_MS));
        WORKER.wait_until(context, until, || {
            ready_worlds().next().is_some()
                || REAP_REQUESTED.load(Ordering::Acquire)
                || crate::thread::reports_pending()
        });
    }
}

fn service(context: &mut ThreadContext, world: &World, queue: &Queue, Work { key, payload }: Work) {
    let (status, value) = match payload {
        WorkPayload::Read(mut request) => {
            let mut scratch = [0u8; READ_BYTES];
            match request.read.step(&mut scratch[..request.wanted]) {
                Ok(None) => return key.resume(world, queue, request),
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
        WorkPayload::WriteConsole(request) => {
            match core::str::from_utf8(&request.bytes[..request.length]) {
                Ok(text) if crate::dev::write_console(text) => (status::OK, request.length as u64),
                Ok(_) => (status::UNAVAILABLE, 0),
                Err(_) => (status::BAD_BUFFER, 0),
            }
        }

        WorkPayload::OpenAt(OpenRequest {
            directory,
            held,
            path,
            len,
            reservation,
        }) => {
            let node = match vfs::resolve(directory, &path[..len]) {
                Ok(node) => node,
                Err(error) => {
                    drop(reservation);
                    let status = match error {
                        vfs::Error::Path(_) => status::BAD_PATH,
                        vfs::Error::NotADirectory | vfs::Error::NotFound => status::NO_ENTRY,
                        vfs::Error::Backend(_) | vfs::Error::NoVolume => status::IO,
                    };
                    return key.finish(world, queue, status, 0);
                }
            };
            let (produced, offered) = match node {
                vfs::Node::File(file) => (
                    crate::object::file(file),
                    held.intersection(Rights::UNIVERSAL).union(Rights::READ),
                ),
                vfs::Node::Directory(directory) => (crate::object::directory(directory), held),
                vfs::Node::Device(_) => {
                    drop(reservation);
                    return key.finish(world, queue, status::DENIED, 0);
                }
            };
            match reservation.install(context, produced, offered, offered) {
                Ok(handle) => (status::OK, handle),
                Err(_) => (status::DENIED, 0),
            }
        }
    };

    key.finish(world, queue, status, value);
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
