use elf64::{Elf, Segment, SegmentKind};
use native_abi::bootstrap::{self, offset, role};
use native_abi::limits::{self, MESSAGE_BYTES, MESSAGE_HANDLES};
use native_abi::ring::{self, Completion, Opcode, Submission, flags, status};
use native_abi::{Call, PAGE_BYTES, Rights, address, entry, message, spawn};
use witness_rt::{Data, Entry, Ring};

const PAGE: u64 = PAGE_BYTES as u64;
const HEADER_PAGE: u64 = address::LOADER - PAGE;
pub(super) const STACK_PAGES: u32 = 4;
const STACK_TOP: u64 = limits::PLACEMENT_START;

#[derive(Debug)]
pub(super) enum Failure {
    Entry,
    Bootstrap,
    Image,
    Ring,
    Child,
    Refused(Opcode, u32),
}

impl Failure {
    pub(super) const fn exit_status(self) -> u64 {
        match self {
            Self::Entry => 1,
            Self::Bootstrap => 2,
            Self::Image => 3,
            Self::Ring => 4,
            Self::Child => 5,
            Self::Refused(opcode, code) => ((opcode.number() as u64) << 32) | code as u64,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Child {
    pub(super) world: u64,
    pub(super) argument: u64,
    pub(super) stack_pages: u32,
    pub(super) grants: Option<BootGrants>,
}

// A sealed object, where a child sees it and its pages. A descendant gets the mapping, no handle.
pub(super) type View = (u64, u64, u32);

pub(super) struct BootProgram {
    pub(super) session: Session,
    pub(super) data: Data,
    image: BootImage,
    templates: Templates,
    pub(super) grants: BootGrants,
}

impl BootProgram {
    pub(super) fn open(entry: &Entry) -> Result<Self, Failure> {
        let (session, data, grants) = BootGrants::open(entry)?;
        let (image, size) = grants.image.ok_or(Failure::Bootstrap)?;
        let quota = grants.quota.ok_or(Failure::Bootstrap)?;
        Ok(Self {
            session,
            data,
            image: BootImage { image, quota, size },
            templates: Templates::default(),
            grants,
        })
    }

    pub(super) fn spawn_connected(&mut self, child: Child) -> Result<(u64, u64), Failure> {
        self.spawn_with_initializer(child, child.world != 0, &[])
    }

    pub(super) fn spawn_with_initializer(
        &mut self,
        child: Child,
        private: bool,
        views: &[View],
    ) -> Result<(u64, u64), Failure> {
        let templates = private.then_some(&mut self.templates);
        let (space, entry) = prepare(
            &mut self.session,
            self.image,
            child.stack_pages,
            views,
            templates,
        )?;
        let endpoints = match self.session.simple(Opcode::ChannelCreate, 0) {
            Ok(endpoints) => endpoints,
            Err(failure) => {
                let _ = self.handle(Opcode::Close, space);
                return Err(failure);
            }
        };
        let result = self.start(child, space, entry, endpoints.value, endpoints.extra);
        match result {
            Ok(process) => Ok((process, endpoints.value)),
            Err(failure) => {
                for handle in [endpoints.value, endpoints.extra] {
                    let _ = self.handle(Opcode::Close, handle);
                }
                let _ = self.handle(Opcode::Close, space);
                Err(failure)
            }
        }
    }

    fn start(
        &mut self,
        child: Child,
        space: u64,
        entry: u64,
        send: u64,
        receive: u64,
    ) -> Result<u64, Failure> {
        if let Some(grants) = child.grants {
            grants.send(&mut self.session, &mut self.data, send)?;
        }
        let mut request = [0; spawn::BYTES];
        request[..4].copy_from_slice(&spawn::VERSION.to_le_bytes());
        for (at, value) in [
            (spawn::offset::WORLD, child.world),
            (spawn::offset::SPACE, space),
            (spawn::offset::ENTRY, entry),
            (spawn::offset::STACK_TOP, STACK_TOP),
            (spawn::offset::ARGUMENT, child.argument),
            (spawn::offset::BOOTSTRAP, receive),
        ] {
            request[at..][..8].copy_from_slice(&value.to_le_bytes());
        }
        Ok(self.request(Opcode::ProcessSpawn, &request)?.value)
    }

    pub(super) fn wait(&mut self, child: u64) -> Result<(u64, u64), Failure> {
        let ended = self.session.simple(Opcode::Wait, child)?;
        self.session.simple(Opcode::Close, child)?;
        Ok((ended.extra, ended.value))
    }

    pub(super) fn request(&mut self, opcode: Opcode, bytes: &[u8]) -> Result<Completion, Failure> {
        self.data.write(0, bytes);
        self.session.simple(opcode, 0)
    }

    pub(super) fn handle(&mut self, opcode: Opcode, handle: u64) -> Result<Completion, Failure> {
        self.session.simple(opcode, handle)
    }
}

#[derive(Default)]
struct Templates {
    initializer: Option<(u64, u64)>,
    executable: Option<(Segment, u64)>,
}

fn prepare(
    session: &mut Session,
    boot: BootImage,
    stack_pages: u32,
    views: &[View],
    mut templates: Option<&mut Templates>,
) -> Result<(u64, u64), Failure> {
    let stack_bytes = u64::from(stack_pages) * PAGE;
    let stack_base = STACK_TOP.checked_sub(stack_bytes).ok_or(Failure::Image)?;
    let guard = stack_base.checked_sub(PAGE).ok_or(Failure::Image)?;
    session.map(0, boot.image, HEADER_PAGE, 1, 0)?;
    let mut header = [0; PAGE_BYTES];
    let prefix = &mut header[..boot.size.min(PAGE_BYTES)];
    Data::mapped(HEADER_PAGE).read(0, prefix);
    session.submit(Submission {
        argument: HEADER_PAGE,
        length: 1,
        ..Submission::simple(Opcode::Unmap, 0, 0)
    })?;

    let elf = Elf::parse(prefix).map_err(|_| Failure::Image)?;
    let space = session.simple(Opcode::SpaceCreate, 0)?.value;
    let result = (|| {
        let mut contains_entry = false;
        for segment in elf.segments() {
            match segment.kind() {
                SegmentKind::Load => {
                    stage(
                        session,
                        space,
                        boot,
                        segment,
                        guard,
                        templates.as_deref_mut(),
                    )?;
                    contains_entry |= segment.is_executable()
                        && elf.entry() >= segment.address()
                        && elf.entry() - segment.address() < segment.memory_size();
                }
                SegmentKind::Interpreter | SegmentKind::Dynamic | SegmentKind::ThreadLocal => {
                    return Err(Failure::Image);
                }
                _ => {}
            }
        }
        if !contains_entry {
            return Err(Failure::Image);
        }
        session.reserve(space, guard, 1)?;
        let stack = session.memory(stack_pages)?;
        let mapped = session.map(space, stack, stack_base, stack_pages, flags::MAP_WRITE);
        let closed = session.simple(Opcode::Close, stack);
        mapped?;
        closed?;
        for &(object, address, pages) in views {
            session.map(space, object, address, pages, 0)?;
        }
        Ok((space, elf.entry()))
    })();
    if result.is_err() {
        let _ = session.simple(Opcode::Close, space);
    }
    result
}

fn stage(
    session: &mut Session,
    space: u64,
    boot: BootImage,
    segment: Segment,
    guard: u64,
    mut templates: Option<&mut Templates>,
) -> Result<(), Failure> {
    let address = segment.address();
    let size = segment.memory_size();
    let pages = u32::try_from(size.div_ceil(PAGE)).map_err(|_| Failure::Image)?;
    if address == 0
        || !address.is_multiple_of(PAGE)
        || size == 0
        || segment.is_oversized()
        || segment.is_write_execute()
        || !segment.contents_fit(boot.size)
        || address
            .checked_add(u64::from(pages) * PAGE)
            .is_none_or(|end| end > guard)
    {
        return Err(Failure::Image);
    }
    let mut first = address;
    let mut count = pages;
    let mut offset = segment.offset();
    let mut file_size = segment.file_size();
    if let Some((cached, object)) = templates.as_ref().and_then(|cache| cache.executable)
        && cached == segment
    {
        session.reserve(space, first, count)?;
        return session.map(space, object, first, count, flags::MAP_EXECUTE);
    }
    if let Some(source) = templates.as_mut().map(|cache| &mut cache.initializer)
        && segment.is_writable()
        && file_size != 0
        && source.is_none_or(|(mapped, _)| mapped == address)
    {
        let template = match *source {
            Some((_, handle)) => handle,
            None => {
                let object = session.memory(1)?;
                let seal = write_image(session, boot.image, object, offset, file_size.min(PAGE))
                    .and_then(|()| {
                        session.submit(Submission {
                            handle: object,
                            flags: flags::SEAL_READ,
                            ..Submission::simple(Opcode::MemorySeal, 0, 0)
                        })
                    });
                match seal {
                    Ok(sealed) => {
                        *source = Some((address, sealed.value));
                        sealed.value
                    }
                    Err(failure) => {
                        let _ = session.simple(Opcode::Close, object);
                        return Err(failure);
                    }
                }
            }
        };
        session.map(space, template, address, 1, flags::MAP_PRIVATE_WRITE)?;
        first += PAGE;
        count -= 1;
        offset += PAGE;
        file_size = file_size.saturating_sub(PAGE);
        if count == 0 {
            return Ok(());
        }
    }
    let mut object = session.memory(count)?;
    let result = (|| {
        write_image(session, boot.image, object, offset, file_size)?;
        let access = if segment.is_writable() {
            flags::MAP_WRITE
        } else {
            let executable = segment.is_executable();
            object = session
                .submit(Submission {
                    handle: object,
                    flags: if executable {
                        flags::SEAL_EXECUTE
                    } else {
                        flags::SEAL_READ
                    },
                    second: if executable { boot.quota } else { 0 },
                    ..Submission::simple(Opcode::MemorySeal, 0, 0)
                })?
                .value;
            if executable {
                session.reserve(space, first, count)?;
                flags::MAP_EXECUTE
            } else {
                0
            }
        };
        session.map(space, object, first, count, access)?;
        Ok(())
    })();
    if result.is_ok()
        && segment.is_executable()
        && let Some(cache) = templates
        && cache.executable.is_none()
    {
        cache.executable = Some((segment, object));
        return Ok(());
    }
    let closed = session.simple(Opcode::Close, object);
    result?;
    closed?;
    Ok(())
}

fn write_image(
    session: &mut Session,
    image: u64,
    object: u64,
    offset: u64,
    length: u64,
) -> Result<(), Failure> {
    if length != 0 {
        session.submit(Submission {
            handle: object,
            second: image,
            argument: offset,
            length: u32::try_from(length).map_err(|_| Failure::Image)?,
            ..Submission::simple(Opcode::MemoryCopy, 0, 0)
        })?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct BootImage {
    image: u64,
    quota: u64,
    size: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct BootGrants {
    pub(super) image: Option<(u64, usize)>,
    pub(super) quota: Option<u64>,
    pub(super) directory: Option<u64>,
    pub(super) console: Option<u64>,
    pub(super) input: Option<u64>,
    pub(super) image_store: Option<u64>,
    pub(super) stored_image: Option<u64>,
    pub(super) crash_log: Option<u64>,
    pub(super) trace: Option<u64>,
}

impl BootGrants {
    pub(super) fn open(entry: &Entry) -> Result<(Session, Data, Self), Failure> {
        if entry.version() != entry::VERSION || entry.bootstrap_handle() == 0 {
            return Err(Failure::Entry);
        }
        let mut data = Data::take(entry).ok_or(Failure::Entry)?;
        let mut session = Session::open(entry)?;
        let grants = Self::read(&mut session, &mut data, entry.bootstrap_handle())?;
        session.simple(Opcode::Close, entry.bootstrap_handle())?;
        Ok((session, data, grants))
    }

    fn send(self, session: &mut Session, data: &mut Data, endpoint: u64) -> Result<(), Failure> {
        let (transfer, traverse, duplicate) = if self.image.is_some() {
            (Rights::TRANSFER, Rights::TRAVERSE, Rights::DUPLICATE)
        } else {
            (Rights::NONE, Rights::NONE, Rights::NONE)
        };
        let offered = [
            (
                role::IMAGE,
                self.image.map(|(handle, _)| handle),
                Rights::TRANSFER.union(Rights::READ).union(Rights::MAP),
            ),
            (
                role::CODE_QUOTA,
                self.quota,
                Rights::TRANSFER.union(Rights::MODIFY).union(Rights::WRITE),
            ),
            (
                role::ROOT_DIRECTORY,
                self.directory,
                Rights::ENUMERATE.union(traverse).union(transfer),
            ),
            (
                role::CONSOLE,
                self.console,
                Rights::WRITE.union(transfer).union(duplicate),
            ),
            (role::INPUT, self.input, Rights::READ.union(transfer)),
            (
                role::IMAGE_STORE,
                self.image_store,
                Rights::READ.union(Rights::TRANSFER),
            ),
            (role::STORED_IMAGE, self.stored_image, Rights::READ),
            (
                role::CRASH_LOG,
                self.crash_log,
                Rights::READ.union(Rights::MAP),
            ),
            (role::TRACE, self.trace, Rights::READ.union(transfer)),
        ];
        let mut roles = [0; 9];
        let mut count = 0;
        let mut message_bytes = [0; message::BYTES_AT];
        for (role, handle, rights) in offered {
            let Some(handle) = handle else { continue };
            roles[count] = role;
            let at = message::ENTRIES_AT + count * message::ENTRY_BYTES;
            message_bytes[at..][..8].copy_from_slice(&handle.to_le_bytes());
            message_bytes[at + 8..][..4].copy_from_slice(&rights.bits().to_le_bytes());
            count += 1;
        }
        let sizes = self.image.map(|(_, size)| [size as u64]);
        let arguments: &[&[u8]] = if sizes.is_some() {
            &[b"witness.elf"]
        } else {
            &[]
        };
        let mut payload = [0; 128];
        let length = bootstrap::encode(
            &roles[..count],
            arguments,
            sizes.as_ref().map_or(&[], |sizes| sizes.as_slice()),
            &mut payload,
        )
        .ok_or(Failure::Bootstrap)?;
        message_bytes[..4].copy_from_slice(&message::VERSION.to_le_bytes());
        message_bytes[message::BYTES..][..4].copy_from_slice(&(length as u32).to_le_bytes());
        message_bytes[message::HANDLES..][..4].copy_from_slice(&(count as u32).to_le_bytes());
        data.write(0, &message_bytes);
        data.write(message::BYTES_AT, &payload[..length]);
        session.simple(Opcode::ChannelWrite, endpoint)?;
        Ok(())
    }

    fn read(session: &mut Session, data: &mut Data, channel: u64) -> Result<Self, Failure> {
        let mut request = [0; message::ENTRIES_AT];
        request[..4].copy_from_slice(&message::VERSION.to_le_bytes());
        request[message::BYTE_CAPACITY..][..4].copy_from_slice(&MESSAGE_BYTES.to_le_bytes());
        request[message::HANDLE_CAPACITY..][..4].copy_from_slice(&MESSAGE_HANDLES.to_le_bytes());
        data.write(0, &request);
        let answer = session.simple(Opcode::ChannelRead, channel)?;
        let mut bytes = [0; MESSAGE_BYTES as usize];
        let payload = bytes
            .get_mut(..answer.value as usize)
            .ok_or(Failure::Bootstrap)?;
        data.read(message::BYTES_AT, payload);
        Self::decode(data, payload, answer.extra as usize).ok_or(Failure::Bootstrap)
    }

    fn decode(data: &Data, bytes: &[u8], handles: usize) -> Option<Self> {
        let half = |at| get(bytes, at).map(u16::from_le_bytes);
        let word = |at| get(bytes, at).map(u32::from_le_bytes);
        if word(offset::MAGIC)? != bootstrap::MAGIC
            || half(offset::MAJOR)? != bootstrap::MAJOR
            || half(offset::MINOR)? < 1
            || word(offset::TOTAL)? as usize != bytes.len()
        {
            return None;
        }
        let first = usize::from(half(offset::ROLES)?);
        let count = usize::from(half(offset::ROLE_COUNT)?);
        if first < bootstrap::HEADER_BYTES || count != handles || count > MESSAGE_HANDLES as usize {
            return None;
        }
        let sizes_at = first + count * bootstrap::ROLE_BYTES;
        let arguments = word(offset::ARGUMENTS)? as usize;
        let length = word(offset::ARGUMENTS_LENGTH)? as usize;
        let sizes = bytes.get(sizes_at..arguments)?;
        let arguments = bytes.get(arguments..arguments.checked_add(length)?)?;
        let mut names = arguments.split_inclusive(|byte| *byte == 0);
        let mut sizes = sizes.chunks_exact(bootstrap::IMAGE_SIZE_BYTES);
        let mut image = None;
        let mut quota = None;
        let mut directory = None;
        let mut console = None;
        let mut input = None;
        let mut image_store = None;
        let mut stored_image = None;
        let mut crash_log = None;
        let mut trace = None;
        for at in (first..sizes_at).step_by(bootstrap::ROLE_BYTES) {
            let index = usize::from(half(at + 2)?);
            if index >= handles {
                return None;
            }
            let handle = || {
                let mut handle = [0; 8];
                data.read(
                    message::ENTRIES_AT + index * message::ENTRY_BYTES,
                    &mut handle,
                );
                u64::from_le_bytes(handle)
            };
            let slot = match half(at)? {
                role::IMAGE => {
                    let name = names.next()?.strip_suffix(&[0])?;
                    let size =
                        usize::try_from(u64::from_le_bytes(sizes.next()?.try_into().ok()?)).ok()?;
                    if name == b"witness.elf"
                        && (size == 0 || image.replace((handle(), size)).is_some())
                    {
                        return None;
                    }
                    continue;
                }
                role::CODE_QUOTA => &mut quota,
                role::ROOT_DIRECTORY => &mut directory,
                role::CONSOLE => &mut console,
                role::INPUT => &mut input,
                role::IMAGE_STORE => &mut image_store,
                role::STORED_IMAGE => &mut stored_image,
                role::CRASH_LOG => &mut crash_log,
                role::TRACE => &mut trace,
                _ => continue,
            };
            if slot.replace(handle()).is_some() {
                return None;
            }
        }
        if sizes.next().is_some() || !sizes.remainder().is_empty() || names.next().is_some() {
            return None;
        }
        Some(Self {
            image,
            quota,
            directory,
            console,
            input,
            image_store,
            stored_image,
            crash_log,
            trace,
        })
    }
}

fn get<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

pub(super) struct Session {
    ring: Ring,
    next: u32,
}

impl Session {
    pub(super) fn open(entry: &Entry) -> Result<Self, Failure> {
        let ring = Ring::take(entry).ok_or(Failure::Ring)?;
        let session = Self::over(ring);
        if session.ring.version() != ring::VERSION || session.rekey_delta() != 0 {
            return Err(Failure::Ring);
        }
        Ok(session)
    }

    // Takes over a ring nothing is pending on.
    pub(super) fn over(ring: Ring) -> Self {
        Self {
            next: ring.submission_head(),
            ring,
        }
    }

    pub(super) fn rekey_delta(&self) -> u64 {
        self.ring.rekey_delta()
    }

    pub(super) fn submit(&mut self, submission: Submission) -> Result<Completion, Failure> {
        let [answer] = self.submit_batch([submission])?;
        Ok(answer)
    }

    pub(super) fn publish(&mut self, batch: &[Submission]) -> Result<u32, Failure> {
        let used = self.next.wrapping_sub(self.ring.submission_head());
        if batch.len() > ring::SUBMISSIONS.saturating_sub(used) as usize {
            return Err(Failure::Ring);
        }
        let first = self.next;
        for &request in batch {
            self.ring.submit(
                self.next,
                Submission {
                    token: self.next,
                    ..request
                },
            );
            self.next = self.next.wrapping_add(1);
        }
        self.ring.publish_submission_tail(self.next);
        Ok(first)
    }

    // Enters the published requests and waits until one of them has completed.
    pub(super) fn enter_and_wait(&self, first: u32) {
        witness_rt::call(Call::RingEnter, 0);
        if self.ring.completion_tail() == first {
            witness_rt::call(Call::RingWait, first.into());
        }
    }

    // Waits for the answers of every request since `first`.
    pub(super) fn collect(
        &mut self,
        first: u32,
        answers: &mut [Completion],
    ) -> Result<(), Failure> {
        if answers.len() > ring::COMPLETIONS as usize
            || self.next.wrapping_sub(first) as usize != answers.len()
        {
            return Err(Failure::Ring);
        }
        let mut posted = self.ring.completion_tail();
        while posted != self.next {
            witness_rt::call(Call::RingWait, posted.into());
            let tail = self.ring.completion_tail();
            // A wait that ends with nothing posted found nothing in flight.
            if tail == posted {
                return Err(Failure::Ring);
            }
            posted = tail;
        }
        for (index, answer) in answers.iter_mut().enumerate() {
            *answer = self.ring.completion(first.wrapping_add(index as u32));
        }
        self.ring.release_completion_head(self.next);
        for (index, answer) in answers.iter().enumerate() {
            if answer.token.wrapping_sub(first) as usize >= answers.len()
                || answers[..index]
                    .iter()
                    .any(|other| other.token == answer.token)
            {
                return Err(Failure::Ring);
            }
        }
        Ok(())
    }

    // Only queue address queries complete inline in batches here. A deferred call runs alone.
    pub(super) fn submit_batch<const N: usize>(
        &mut self,
        requests: [Submission; N],
    ) -> Result<[Completion; N], Failure> {
        if N > 1
            && requests.iter().any(|request| {
                !matches!(
                    request.opcode,
                    Opcode::VirtioBlockQueue | Opcode::VirtioNetworkQueue | Opcode::E1000eQueue
                )
            })
        {
            return Err(Failure::Ring);
        }
        let mut answers = [Completion {
            token: 0,
            status: 0,
            value: 0,
            extra: 0,
        }; N];
        let capacity = ring::SUBMISSIONS as usize;
        for (batch, out) in requests.chunks(capacity).zip(answers.chunks_mut(capacity)) {
            let first = self.publish(batch)?;
            self.enter_and_wait(first);
            self.collect(first, out)?;
            for (index, (answer, request)) in out.iter().zip(batch).enumerate() {
                if answer.token != first.wrapping_add(index as u32) {
                    return Err(Failure::Ring);
                }
                if answer.status != status::OK {
                    return Err(Failure::Refused(request.opcode, answer.status));
                }
            }
        }
        Ok(answers)
    }

    pub(super) fn simple(&mut self, opcode: Opcode, handle: u64) -> Result<Completion, Failure> {
        self.submit(Submission {
            handle,
            ..Submission::simple(opcode, 0, 0)
        })
    }

    pub(super) fn memory(&mut self, pages: u32) -> Result<u64, Failure> {
        Ok(self
            .submit(Submission {
                argument: u64::from(pages),
                ..Submission::simple(Opcode::MemoryCreate, 0, 0)
            })?
            .value)
    }

    fn reserve(&mut self, space: u64, address: u64, pages: u32) -> Result<(), Failure> {
        self.submit(Submission {
            handle: space,
            offset: address,
            argument: u64::from(pages),
            ..Submission::simple(Opcode::Reserve, 0, 0)
        })
        .map(|_| ())
    }

    pub(super) fn map(
        &mut self,
        space: u64,
        memory: u64,
        address: u64,
        pages: u32,
        access: u64,
    ) -> Result<(), Failure> {
        self.submit(Submission {
            handle: space,
            second: memory,
            argument: address,
            length: pages,
            flags: access,
            ..Submission::simple(Opcode::Map, 0, 0)
        })
        .map(|_| ())
    }
}
