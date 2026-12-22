use native_abi::limits::READ_BYTES;
use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::boxes::{BATCH_BYTES, Header, MEDIA_FILE, SECTOR_BYTES};
use native_abi::{Call, PAGE_BYTES, Rights, witness};
use virtio::block::queue::{Operation, PAGES, PAIRS, Queue, REQUESTS};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session, View};
use crate::gate::call;
use crate::packet::{offer_packet, read_packet, send_packet};
use crate::queue_pages::QueuePages;
use crate::worlds::{CHILD_FRAMES, create_world, retire_world};
use crate::{MEDIA, MILLISECOND, uptime};

const QUEUE: u64 = 0x4000_0000;
const STAGING: u64 = 0x4400_0000;
const CONTROL: u64 = 0x4800_0000;
const PAGE: u64 = PAGE_BYTES as u64;
const BATCH_PAGES: u32 = (BATCH_BYTES / PAGE) as u32;
const TIMEOUT_NS: u64 = 5_000 * MILLISECOND;

const _: () = assert!(
    BATCH_BYTES == (REQUESTS * SECTOR_BYTES) as u64,
    "a batch is not a full queue"
);

pub(super) struct Media {
    pub(super) header: Header,
    // The kernel, the initial file system and the root image, sealed, with their pages.
    pub(super) images: [(u64, u32); 3],
}

impl Media {
    pub(super) fn views(&self, at: [u64; 3]) -> [View; 3] {
        core::array::from_fn(|index| {
            let (object, pages) = self.images[index];
            (object, at[index], pages)
        })
    }
}

// The media's steps, readable once `load` has mapped them.
pub(super) fn step(index: u32) -> [u8; SECTOR_BYTES] {
    read_sector(u64::from(index) + 1)
}

fn read_sector(index: u64) -> [u8; SECTOR_BYTES] {
    let at = index * SECTOR_BYTES as u64;
    let mut sector = [0; SECTOR_BYTES];
    Data::mapped(CONTROL + at / PAGE * PAGE).read((at % PAGE) as usize, &mut sector);
    sector
}

// Where a batch of the media lands before the manager copies it into an object of its own.
enum Source {
    Driver {
        world: u64,
        process: u64,
        channel: u64,
        queue: u64,
    },
    File {
        file: u64,
        staging: u64,
    },
}

impl Source {
    fn open(program: &mut BootProgram) -> Result<Self, Failure> {
        let queue = program.session.submit(Submission {
            second: 1,
            flags: flags::BLOCK_QUEUE,
            ..Submission::simple(Opcode::MemoryCreate, 0, PAGES as u64)
        });
        match queue {
            Ok(queue) => Self::start_driver(program, queue.value),
            Err(Failure::Refused(_, status::UNAVAILABLE)) => Self::open_file(program),
            Err(failure) => Err(failure),
        }
    }

    fn start_driver(program: &mut BootProgram, queue: u64) -> Result<Self, Failure> {
        let world = create_world(program, CHILD_FRAMES, 1)?;
        let (process, channel) = program.spawn_connected(Child {
            world,
            argument: MEDIA,
            stack_pages: STACK_PAGES,
            grants: None,
        })?;
        let attached = program.session.submit(Submission {
            second: queue,
            ..Submission::about(Opcode::VirtioBlockAttach, 0, world, 0)
        })?;
        let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
        offer_packet(
            program,
            channel,
            &attached.value.to_le_bytes(),
            [(queue, rights)],
        )?;
        Ok(Self::Driver {
            world,
            process,
            channel,
            queue,
        })
    }

    fn open_file(program: &mut BootProgram) -> Result<Self, Failure> {
        let directory = program.grants.directory.ok_or(Failure::Bootstrap)?;
        program.data.write(0, MEDIA_FILE.as_bytes());
        let path = Submission::about(Opcode::OpenAt, 0, directory, 0);
        let file = program
            .session
            .submit(path.bytes(0, 0, MEDIA_FILE.len() as u32))?
            .value;
        let staging = program.session.memory(BATCH_PAGES)?;
        program
            .session
            .map(0, staging, STAGING, BATCH_PAGES, flags::MAP_WRITE)?;
        Ok(Self::File { file, staging })
    }

    fn fill(&self, program: &mut BootProgram, start: u64) -> Result<(), Failure> {
        let (session, data) = (&mut program.session, &mut program.data);
        match *self {
            Self::Driver { channel, .. } => {
                let sector = (start / SECTOR_BYTES as u64).to_le_bytes();
                send_packet(session, data, channel, &sector, &[])?;
                let (served, []) = read_packet::<8, 0>(session, data, channel)?;
                if served != sector {
                    return Err(Failure::Child);
                }
            }
            Self::File { file, .. } => {
                let mut bytes = [0; READ_BYTES];
                for at in (0..BATCH_BYTES).step_by(READ_BYTES) {
                    let read = Submission::about(Opcode::Read, 0, file, 0)
                        .offset(start + at)
                        .bytes(0, 0, READ_BYTES as u32);
                    if session.submit(read)?.value != READ_BYTES as u64 {
                        return Err(Failure::Image);
                    }
                    data.read(0, &mut bytes);
                    Data::mapped(STAGING + at / PAGE * PAGE).write((at % PAGE) as usize, &bytes);
                }
            }
        }
        Ok(())
    }

    // The object that holds a page of the batch, and where.
    const fn page(&self, index: u64) -> (u64, u64) {
        match *self {
            // The device's pages follow the driver's in each pair, and pair 0 holds the rings.
            Self::Driver { queue, .. } => (queue, ((1 + index) * 2 + 1) * PAGE),
            Self::File { staging, .. } => (staging, index * PAGE),
        }
    }

    // Copies what the source holds, then seals the copy, so nothing can change it again.
    fn read(
        &self,
        program: &mut BootProgram,
        start: u64,
        bytes: u64,
    ) -> Result<(u64, u32), Failure> {
        let pages = u32::try_from(bytes.div_ceil(PAGE)).map_err(|_| Failure::Image)?;
        let object = program.session.memory(pages)?;
        for page in 0..u64::from(pages) {
            let batch_page = page % u64::from(BATCH_PAGES);
            if batch_page == 0 {
                self.fill(program, start + page * PAGE)?;
            }
            let (second, argument) = self.page(batch_page);
            program.session.submit(Submission {
                handle: object,
                second,
                argument,
                offset: page * PAGE,
                length: PAGE_BYTES as u32,
                ..Submission::simple(Opcode::MemoryCopy, 0, 0)
            })?;
        }
        let sealed = program.session.submit(Submission {
            handle: object,
            flags: flags::SEAL_READ,
            ..Submission::simple(Opcode::MemorySeal, 0, 0)
        })?;
        Ok((sealed.value, pages))
    }

    fn close(self, program: &mut BootProgram) -> Result<(), Failure> {
        let handles = match self {
            Self::Driver {
                world,
                process,
                channel,
                queue,
            } => {
                retire_world(program, world)?;
                program.wait(process)?;
                [channel, queue]
            }
            Self::File { file, staging } => {
                unmap(program, STAGING, BATCH_PAGES)?;
                [file, staging]
            }
        };
        for handle in handles {
            program.handle(Opcode::Close, handle)?;
        }
        Ok(())
    }
}

fn unmap(program: &mut BootProgram, address: u64, pages: u32) -> Result<(), Failure> {
    program
        .session
        .submit(Submission {
            length: pages,
            ..Submission::simple(Opcode::Unmap, 0, address)
        })
        .map(|_| ())
}

pub(super) fn load(program: &mut BootProgram) -> Result<Media, Failure> {
    let source = Source::open(program)?;
    let (first, pages) = source.read(program, 0, BATCH_BYTES)?;
    program.session.map(0, first, CONTROL, pages, 0)?;
    let header = Header::decode(&read_sector(0)).ok_or(Failure::Image)?;
    unmap(program, CONTROL, pages)?;
    program.handle(Opcode::Close, first)?;

    let (control, pages) = source.read(program, 0, header.control_bytes())?;
    program.session.map(0, control, CONTROL, pages, 0)?;
    program.handle(Opcode::Close, control)?;
    if Header::decode(&read_sector(0)) != Some(header) {
        return Err(Failure::Image);
    }
    let [kernel, initramfs, root, _] = header.bounds();
    let images = [
        source.read(program, kernel, header.kernel.into())?,
        source.read(program, initramfs, header.initramfs.into())?,
        source.read(program, root, header.root.into())?,
    ];
    source.close(program)?;
    Ok(Media { header, images })
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (generation, [memory]) = read_packet(&mut session, &mut data, channel)?;
    let generation = u64::from_le_bytes(generation);
    session.map(0, memory, QUEUE, PAGES as u32, flags::MAP_WRITE)?;
    let requests: [Submission; PAIRS] = core::array::from_fn(|pair| Submission {
        offset: pair as u64,
        ..Submission::simple(Opcode::VirtioBlockQueue, 0, generation)
    });
    let addresses = session
        .submit_batch(requests)?
        .map(|answer| [answer.value, answer.extra]);
    let mut queue = Queue::new(addresses);
    let mut pages = QueuePages(QUEUE);
    loop {
        let first = match read_packet::<8, 0>(&mut session, &mut data, channel) {
            Ok((first, [])) => first,
            Err(Failure::Refused(Opcode::ChannelRead, status::PEER_CLOSED)) => {
                return Ok(witness::AGREED);
            }
            Err(failure) => return Err(failure),
        };
        let sector = u64::from_le_bytes(first);
        let operations: [_; REQUESTS] =
            core::array::from_fn(|member| Operation::Read(sector + member as u64));
        let batch = queue
            .submit(&mut pages, &operations, true)
            .ok_or(Failure::Child)?;
        let notify = [generation, 0, 0, 0, 0];
        let mut sequence = call(Call::BlockNotify, Opcode::VirtioBlockNotify, notify)?;
        let deadline = uptime().saturating_add(TIMEOUT_NS);
        while !queue.poll(&pages, batch).ok_or(Failure::Child)? {
            sequence = call(
                Call::BlockWait,
                Opcode::VirtioBlockInterrupt,
                [generation, 0, sequence, deadline, 0],
            )?;
        }
        send_packet(&mut session, &mut data, channel, &first, &[])?;
    }
}
