use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::boxes::{BATCH_BYTES, Header, SECTOR_BYTES};
use native_abi::{Call, PAGE_BYTES, Rights, witness};
use virtio::block::queue::{Operation, PAGES, PAIRS, Queue, REQUESTS};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session, View};
use crate::packet::{offer_packet, read_packet, send_packet};
use crate::queue_pages::QueuePages;
use crate::worlds::{CHILD_FRAMES, create_world, retire_world};
use crate::{MEDIA, MILLISECOND, call, uptime};

const QUEUE: u64 = 0x4000_0000;
const CONTROL: u64 = 0x4800_0000;
const PAGE: u64 = PAGE_BYTES as u64;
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

struct Reader {
    channel: u64,
    queue: u64,
}

impl Reader {
    // Copies what the device wrote, then seals the copy, so nothing can change it again.
    fn read(
        &self,
        program: &mut BootProgram,
        start: u64,
        bytes: u64,
    ) -> Result<(u64, u32), Failure> {
        let pages = u32::try_from(bytes.div_ceil(PAGE)).map_err(|_| Failure::Image)?;
        let object = program.session.memory(pages)?;
        for page in 0..u64::from(pages) {
            let batch_page = page % (BATCH_BYTES / PAGE);
            if batch_page == 0 {
                let sector = (start + page * PAGE) / SECTOR_BYTES as u64;
                let (session, data) = (&mut program.session, &mut program.data);
                send_packet(session, data, self.channel, &sector.to_le_bytes(), &[])?;
                let (served, []) = read_packet::<8, 0>(session, data, self.channel)?;
                if served != sector.to_le_bytes() {
                    return Err(Failure::Child);
                }
            }
            // The device's pages follow the driver's in each pair, and pair 0 holds the rings.
            program.session.submit(Submission {
                handle: object,
                second: self.queue,
                argument: ((1 + batch_page) * 2 + 1) * PAGE,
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
}

pub(super) fn load(program: &mut BootProgram) -> Result<Media, Failure> {
    let queue = program
        .session
        .submit(Submission {
            second: 1,
            flags: flags::BLOCK_QUEUE,
            ..Submission::simple(Opcode::MemoryCreate, 0, PAGES as u64)
        })?
        .value;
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
    let reader = Reader { channel, queue };
    let (first, pages) = reader.read(program, 0, BATCH_BYTES)?;
    program.session.map(0, first, CONTROL, pages, 0)?;
    let header = Header::decode(&read_sector(0)).ok_or(Failure::Image)?;
    program.session.submit(Submission {
        length: pages,
        ..Submission::simple(Opcode::Unmap, 0, CONTROL)
    })?;
    program.handle(Opcode::Close, first)?;

    let (control, pages) = reader.read(program, 0, header.control_bytes())?;
    program.session.map(0, control, CONTROL, pages, 0)?;
    program.handle(Opcode::Close, control)?;
    if Header::decode(&read_sector(0)) != Some(header) {
        return Err(Failure::Image);
    }
    let [kernel, initramfs, root, _] = header.bounds();
    let images = [
        reader.read(program, kernel, header.kernel.into())?,
        reader.read(program, initramfs, header.initramfs.into())?,
        reader.read(program, root, header.root.into())?,
    ];
    retire_world(program, world)?;
    program.wait(process)?;
    for handle in [channel, queue] {
        program.handle(Opcode::Close, handle)?;
    }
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
