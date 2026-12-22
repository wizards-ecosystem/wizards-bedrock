use box_platform::{
    ACPI_TABLE_BYTES, ACPI_TABLES, BlockAccess, BlockOperation, Device, Effect, Facts, Fault,
    GENERATION_ID_BYTES, GuestMemory, IDENTITY_BYTES, Outcome, Platform, RECEIVE_QUEUE, Request,
    TRANSMIT_QUEUE, Work, write_acpi_tables,
};
use linux_boot::{
    AcpiTables, BOOT_PAGE_BYTES, BootPages, BootRequest, Entry64, IDENTITY_TABLE_PAGES,
    RNG_SEED_BYTES, STAGING_PREFIX_BYTES, StagedBoot, stage_boot,
};
use native_abi::guest::{COPY_BYTES, DeviceFacts, Event, Exit, Resume};
use native_abi::ring::{Opcode, Submission};
use native_abi::witness::boxes::{SECTOR_BYTES, TEXT_BYTES};
use native_abi::{Call, PAGE_BYTES, witness};
use virtio::net::MAX_FRAME;
use witness_rt::{Data, Entry};

use crate::boot_program::{Failure, Session};
use crate::gate::call;
use crate::mailbox::{self, CHECKPOINT, CONSOLE, FRAME, MAIL_BYTES, POWERED_OFF, Patience};
use crate::packet::read_packet;
use crate::{MILLISECOND, uptime};

pub(super) const RAM_BYTES: u64 = 128 << 20;
pub(super) const STACK_PAGES: u32 = 16;
// Every box's guest has this address, since a clone keeps what its image was booted with.
pub(super) const ADDRESS: [u8; 6] = [0x02, 0x42, 0x4f, 0x58, 0, 0];
// Where the manager maps the kernel, the initial file system and the root image.
pub(super) const VIEWS: [u64; 3] = [KERNEL, INITRAMFS, ROOT];
pub(super) const SETUP_BYTES: usize = 28;

const KERNEL: u64 = 0x5000_0000;
const INITRAMFS: u64 = 0x6000_0000;
const ROOT: u64 = 0x4000_0000;
const COMMAND_LINE: &[u8] =
    b"console=ttyS0 loglevel=5 nolapic tsc=reliable io_delay=none panic=-1 earlycon=uart8250,io,0x3f8";
const BLOCK: usize = 0;
const NETWORK: usize = 1;
const ENTROPY: usize = 2;
const CONSOLE_BYTES: usize = 512;
const ENTROPY_BYTES: usize = 256;
// How long the guest runs before the monitor looks at its channel again.
const SLICE: u64 = 2 * MILLISECOND;

pub(super) struct Setup {
    pub(super) wall_seconds: u64,
    pub(super) sizes: [u32; 3],
    // The grant of the device its guest is to own, or zero.
    pub(super) device: u64,
}

impl Setup {
    pub(super) fn encode(&self) -> [u8; SETUP_BYTES] {
        let mut bytes = [0; SETUP_BYTES];
        let (words, sizes) = bytes.split_at_mut(16);
        let (wall, device) = words.split_at_mut(8);
        wall.copy_from_slice(&self.wall_seconds.to_le_bytes());
        device.copy_from_slice(&self.device.to_le_bytes());
        for (field, size) in sizes.chunks_exact_mut(4).zip(self.sizes) {
            field.copy_from_slice(&size.to_le_bytes());
        }
        bytes
    }

    fn decode(bytes: [u8; SETUP_BYTES]) -> Self {
        let (words, _) = bytes.as_chunks::<4>();
        let [w0, w1, d0, d1, kernel, initramfs, root] =
            core::array::from_fn(|index| u32::from_le_bytes(words[index]));
        let wide = |low: u32, high: u32| u64::from(low) | u64::from(high) << 32;
        Self {
            wall_seconds: wide(w0, w1),
            device: wide(d0, d1),
            sizes: [kernel, initramfs, root],
        }
    }
}

struct Ram(u64);

impl Ram {
    fn transfer(
        address: u64,
        bytes: usize,
        mut copy: impl FnMut(u64, core::ops::Range<usize>) -> u64,
    ) -> Result<(), Fault> {
        for at in (0..bytes).step_by(COPY_BYTES) {
            let address = address.checked_add(at as u64).ok_or(Fault)?;
            if copy(address, at..bytes.min(at + COPY_BYTES)) != 0 {
                return Err(Fault);
            }
        }
        Ok(())
    }
}

impl GuestMemory for Ram {
    fn read(&self, address: u64, into: &mut [u8]) -> Result<(), Fault> {
        Self::transfer(address, into.len(), |address, range| {
            witness_rt::guest_read(self.0, address, &mut into[range])
        })
    }

    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Fault> {
        Self::transfer(address, bytes.len(), |address, range| {
            witness_rt::guest_write(self.0, address, &bytes[range])
        })
    }
}

fn read_view(base: u64, offset: u64, into: &mut [u8]) {
    let mut done = 0;
    while done < into.len() {
        let at = base + offset + done as u64;
        let within = (at % PAGE_BYTES as u64) as usize;
        let bytes = (into.len() - done).min(PAGE_BYTES - within);
        Data::mapped(at - within as u64).read(within, &mut into[done..done + bytes]);
        done += bytes;
    }
}

fn copy_view(
    ram: &mut Ram,
    base: u64,
    source: core::ops::Range<u64>,
    target: u64,
) -> Result<(), Fault> {
    let mut chunk = [0; COPY_BYTES];
    let bytes = source.end - source.start;
    for at in (0..bytes).step_by(COPY_BYTES) {
        let chunk = &mut chunk[..(bytes - at).min(COPY_BYTES as u64) as usize];
        read_view(base, source.start + at, chunk);
        ram.write(target + at, chunk)?;
    }
    Ok(())
}

fn random(session: &mut Session, data: &Data, into: &mut [u8]) -> Result<(), Failure> {
    let request = Submission::simple(Opcode::Random, 0, 0).bytes(0, 0, into.len() as u32);
    if session.submit(request)?.value != into.len() as u64 {
        return Err(Failure::Child);
    }
    data.read(0, into);
    Ok(())
}

fn outside(_: Fault) -> Failure {
    Failure::Image
}

#[inline(never)]
fn stage(
    session: &mut Session,
    data: &Data,
    ram: &mut Ram,
    [kernel, initramfs, _]: [u32; 3],
) -> Result<StagedBoot, Failure> {
    let mut prefix = [0; STAGING_PREFIX_BYTES];
    read_view(KERNEL, 0, &mut prefix);
    let mut seed = [0; RNG_SEED_BYTES];
    random(session, data, &mut seed)?;
    let mut generation = [0; GENERATION_ID_BYTES];
    random(session, data, &mut generation)?;
    let acpi = AcpiTables {
        reserved: ACPI_TABLES..ACPI_TABLES + ACPI_TABLE_BYTES as u64,
        root_pointer: ACPI_TABLES,
    };
    let [mut parameters, mut command_line, mut setup_data] = [[0; BOOT_PAGE_BYTES]; 3];
    let staged = stage_boot(
        &BootRequest {
            prefix: &prefix,
            file_bytes: kernel.into(),
            ram_bytes: RAM_BYTES,
            command_line: COMMAND_LINE,
            initrd_bytes: initramfs.into(),
            acpi: Some(&acpi),
            rng_seed: &seed,
        },
        BootPages {
            parameters: &mut parameters,
            command_line: &mut command_line,
            setup_data: &mut setup_data,
        },
    )
    .map_err(|_| Failure::Image)?;
    for (range, page) in [
        (StagedBoot::PARAMETERS, &parameters),
        (StagedBoot::COMMAND_LINE, &command_line),
        (StagedBoot::SETUP_DATA, &setup_data),
    ] {
        ram.write(range.start, page).map_err(outside)?;
    }
    write_acpi_tables(&mut parameters, generation);
    ram.write(ACPI_TABLES, &parameters).map_err(outside)?;
    let plan = staged.kernel();
    let file = plan.file.clone();
    copy_view(ram, KERNEL, file, plan.destination.start).map_err(outside)?;
    let initrd = staged.initrd().start;
    copy_view(ram, INITRAMFS, 0..initramfs.into(), initrd).map_err(outside)?;
    Ok(staged)
}

#[inline(never)]
fn write_tables(ram: &mut Ram, staged: &StagedBoot) -> Result<(), Fault> {
    let mut tables: [_; IDENTITY_TABLE_PAGES] = core::array::from_fn(|_| [0; BOOT_PAGE_BYTES]);
    staged.write_identity_tables(&mut tables);
    ram.write(Entry64::CR3, tables.as_flattened())?;
    let descriptors = [0, 0, Entry64::CODE_DESCRIPTOR, Entry64::DATA_DESCRIPTOR];
    let descriptors = descriptors.map(u64::to_le_bytes);
    ram.write(Entry64::GDTR_BASE, descriptors.as_flattened())
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (setup, []) = read_packet(&mut session, &mut data, channel)?;
    let Setup {
        wall_seconds,
        sizes,
        device,
    } = Setup::decode(setup);
    let guest = session
        .submit(Submission::simple(Opcode::GuestCreate, 0, RAM_BYTES))?
        .value;
    let mut ram = Ram(guest);
    let staged = stage(&mut session, &data, &mut ram, sizes)?;
    write_tables(&mut ram, &staged).map_err(outside)?;
    for (view, bytes) in [(KERNEL, sizes[0]), (INITRAMFS, sizes[1])] {
        session.submit(Submission {
            length: bytes.div_ceil(PAGE_BYTES as u32),
            ..Submission::simple(Opcode::Unmap, 0, view)
        })?;
    }
    // Attaching gives the guest all its RAM, which the world cannot hold beside the two files.
    let owned = if device == 0 {
        None
    } else {
        Some(attach(guest, device)?)
    };
    let Entry64 { rip, rsi } = staged.entry64();
    call(
        Call::GuestStart,
        Opcode::GuestCreate,
        [guest, rip, rsi, Entry64::CR3, Entry64::GDTR_BASE],
    )?;
    let devices = [
        Some(Device::Block {
            sectors: u64::from(sizes[2]).div_ceil(SECTOR_BYTES as u64),
            access: BlockAccess::ReadOnly,
        }),
        Some(Device::Network { address: ADDRESS }),
        Some(Device::Entropy),
    ];
    Monitor {
        platform: Platform::new(devices, owned, wall_seconds, uptime()),
        device,
        session,
        data,
        channel,
        ram,
        console: [0; CONSOLE_BYTES],
        printed: 0,
        typed: [0; TEXT_BYTES],
        waiting: 0..0,
    }
    .run()
}

fn attach(guest: u64, generation: u64) -> Result<Facts, Failure> {
    let mut facts = [0; DeviceFacts::BYTES];
    let answer = witness_rt::guest_attach(guest, generation, &mut facts);
    if answer != 0 {
        return Err(Failure::Refused(
            Opcode::DeviceGrant,
            answer.wrapping_neg() as u32,
        ));
    }
    let facts = DeviceFacts::decode(&facts);
    Ok(Facts {
        identity: facts.identity,
        class: facts.class,
        subsystem: facts.subsystem,
        bars: facts.bars.map(|bar| (bar.register, bar.bytes)),
    })
}

struct Monitor {
    platform: Platform,
    // The grant of the device the guest owns, or zero.
    device: u64,
    session: Session,
    data: Data,
    channel: u64,
    ram: Ram,
    // What the guest printed and the manager has not taken yet.
    console: [u8; CONSOLE_BYTES],
    printed: usize,
    // What the manager typed and the serial port has not taken yet.
    typed: [u8; TEXT_BYTES],
    waiting: core::ops::Range<usize>,
}

impl Monitor {
    fn run(mut self) -> Result<u64, Failure> {
        let mut resume = Resume::default();
        let mut interruptible = false;
        let mut halted = false;
        let mut looked = 0;
        loop {
            let now = uptime();
            self.platform.advance(now);
            if now != looked {
                looked = now;
                self.exchange(Patience::Poll)?;
            }
            if interruptible && resume.interrupt.is_none() {
                resume.interrupt = self.platform.acknowledge_interrupt();
            }
            resume.wants_window = self.platform.interrupt_pending();
            if halted && resume.interrupt.is_none() && !resume.wants_window {
                self.sleep(now)?;
                // Only a run takes a message of the device that may have ended the sleep.
                halted = self.device == 0;
                continue;
            }
            let slice = now.saturating_add(SLICE);
            let deadline = self.deadline().map_or(slice, |next| next.min(slice));
            let word = witness_rt::call_with(
                Call::GuestRun,
                [self.ram.0, resume.encode(), deadline, 0, 0],
            );
            let exit =
                Exit::decode(word).map_err(|code| Failure::Refused(Opcode::GuestCreate, code))?;
            resume = Resume::default();
            interruptible = exit.interruptible;
            halted = exit.event == Event::Halted;
            match exit.event {
                Event::PortRead { port, width } => {
                    let width = port_width(width);
                    resume.read = Some(self.platform.read_port(port, width, uptime()));
                }
                Event::PortWrite { port, width, value } => {
                    let width = port_width(width);
                    match self.platform.write_port(port, width, value, uptime()) {
                        Effect::Nothing => self.collect_console(),
                        Effect::QueueNotified { device, queue } => self.serve(device, queue)?,
                        Effect::PowerOff => return self.power_off(),
                        Effect::Reset => return Err(Failure::Child),
                    }
                }
                Event::Halted | Event::Interruptible | Event::Deadline => {}
                Event::DeviceMessage => self.platform.raise_message(),
                Event::Shutdown
                | Event::OutsideRam { .. }
                | Event::NoMemory
                | Event::Unsupported { .. } => {
                    return Err(Failure::Refused(Opcode::GuestCreate, word as u32));
                }
            }
        }
    }

    // The world's clock moves by whole milliseconds, so an earlier end would only spin.
    fn deadline(&self) -> Option<u64> {
        self.platform
            .next_deadline()
            .map(|next| next.next_multiple_of(MILLISECOND))
    }

    fn sleep(&mut self, now: u64) -> Result<(), Failure> {
        self.flush_console()?;
        if !self.waiting.is_empty() {
            return self.pause();
        }
        let limit = if self.printed != 0 {
            Some(MILLISECOND)
        } else {
            self.deadline().map(|next| next.saturating_sub(now).max(1))
        };
        let patience = match limit {
            _ if self.device != 0 => Patience::Device(self.device, limit),
            Some(nanoseconds) => Patience::For(nanoseconds),
            None => Patience::Endless,
        };
        self.exchange(patience)
    }

    fn pause(&mut self) -> Result<(), Failure> {
        let timer = Submission::simple(Opcode::Timer, 0, MILLISECOND);
        self.session.submit(timer).map(|_| ())
    }

    fn exchange(&mut self, mut patience: Patience) -> Result<(), Failure> {
        self.flush_console()?;
        let mut mail = [0; MAIL_BYTES];
        loop {
            self.type_waiting();
            if !self.waiting.is_empty() {
                return Ok(());
            }
            let (session, data) = (&mut self.session, &mut self.data);
            let Some((kind, bytes)) =
                mailbox::receive(session, data, self.channel, patience, &mut mail)?
            else {
                return Ok(());
            };
            match kind {
                FRAME => self.deliver(bytes)?,
                CONSOLE => {
                    self.typed
                        .get_mut(..bytes.len())
                        .ok_or(Failure::Child)?
                        .copy_from_slice(bytes);
                    self.waiting = 0..bytes.len();
                }
                CHECKPOINT => self.checkpoint()?,
                _ => return Err(Failure::Child),
            }
            patience = Patience::Poll;
        }
    }

    fn type_waiting(&mut self) {
        let accepted = self.platform.feed_serial(&self.typed[self.waiting.clone()]);
        self.waiting.start += accepted;
    }

    fn collect_console(&mut self) {
        self.printed += self
            .platform
            .drain_serial(&mut self.console[self.printed..]);
    }

    fn flush_console(&mut self) -> Result<(), Failure> {
        self.collect_console();
        if self.printed != 0
            && mailbox::send(
                &mut self.session,
                &mut self.data,
                self.channel,
                CONSOLE,
                &self.console[..self.printed],
            )?
        {
            self.printed = 0;
        }
        Ok(())
    }

    // The original keeps its channel and its console. A clone starts with an empty console on the
    // channel its creator gave it, and its guest learns that it is one.
    fn checkpoint(&mut self) -> Result<(), Failure> {
        let identity = witness_rt::checkpoint();
        if identity.cast_signed() < 0 {
            return Err(Failure::Refused(
                Opcode::WorldFreeze,
                identity.wrapping_neg() as u32,
            ));
        }
        if identity == 0 {
            return Ok(());
        }
        let delta = self.session.rekey_delta();
        self.channel ^= delta;
        self.ram.0 ^= delta;
        while self.platform.drain_serial(&mut self.console) != 0 {}
        self.printed = 0;
        let mut generation = [0; GENERATION_ID_BYTES];
        random(&mut self.session, &self.data, &mut generation)?;
        self.platform
            .change_generation(&mut self.ram, generation)
            .map_err(outside)
    }

    fn power_off(&mut self) -> Result<u64, Failure> {
        loop {
            self.flush_console()?;
            if self.printed == 0
                && mailbox::send(
                    &mut self.session,
                    &mut self.data,
                    self.channel,
                    POWERED_OFF,
                    &[],
                )?
            {
                return Ok(witness::AGREED);
            }
            self.pause()?;
        }
    }

    // A frame the guest has no buffer for is lost, as on any card.
    fn deliver(&mut self, frame: &[u8]) -> Result<(), Failure> {
        let request = self
            .platform
            .next_request(&mut self.ram, NETWORK, RECEIVE_QUEUE);
        if let Some(Request { token, data, .. }) = request {
            let outcome = match data.write(&mut self.ram, 0, frame) {
                Ok(()) => Outcome::Done {
                    written: frame.len() as u32,
                },
                Err(Fault) => Outcome::Failed,
            };
            self.platform.finish(&mut self.ram, token, outcome);
        }
        Ok(())
    }

    fn serve(&mut self, device: usize, queue: u16) -> Result<(), Failure> {
        let served = match device {
            BLOCK | ENTROPY => true,
            NETWORK => queue == TRANSMIT_QUEUE,
            _ => false,
        };
        while served
            && let Some(Request { token, work, data }) =
                self.platform.next_request(&mut self.ram, device, queue)
        {
            let outcome = match work {
                Work::Block(operation) => self.read_disk(operation, &data),
                Work::Transmit => self.transmit(&data)?,
                Work::Entropy => self.fill(&data)?,
                Work::Receive => Outcome::Failed,
            };
            self.platform.finish(&mut self.ram, token, outcome);
        }
        Ok(())
    }

    fn read_disk(&mut self, operation: BlockOperation, data: &box_platform::Buffers) -> Outcome {
        match operation {
            BlockOperation::Read { sector, sectors } => {
                let start = sector * SECTOR_BYTES as u64;
                let bytes = sectors * SECTOR_BYTES as u32;
                let mut chunk = [0; COPY_BYTES];
                for at in (0..bytes).step_by(COPY_BYTES) {
                    let chunk = &mut chunk[..(bytes - at).min(COPY_BYTES as u32) as usize];
                    read_view(ROOT, start + u64::from(at), chunk);
                    if data.write(&mut self.ram, at, chunk).is_err() {
                        return Outcome::Failed;
                    }
                }
                Outcome::Done { written: bytes }
            }
            BlockOperation::Identify => {
                let mut identity = [0; IDENTITY_BYTES];
                identity[..11].copy_from_slice(b"bedrock-box");
                match data.write(&mut self.ram, 0, &identity) {
                    Ok(()) => Outcome::Done {
                        written: IDENTITY_BYTES as u32,
                    },
                    Err(Fault) => Outcome::Failed,
                }
            }
            BlockOperation::Flush => Outcome::Done { written: 0 },
            BlockOperation::Write { .. } => Outcome::Failed,
        }
    }

    // A full channel loses the frame, as a full switch port does.
    fn transmit(&mut self, data: &box_platform::Buffers) -> Result<Outcome, Failure> {
        let mut frame = [0; MAX_FRAME];
        let Some(frame) = frame.get_mut(..data.bytes() as usize) else {
            return Ok(Outcome::Failed);
        };
        if data.read(&self.ram, 0, frame).is_err() {
            return Ok(Outcome::Failed);
        }
        let (session, bytes) = (&mut self.session, &mut self.data);
        mailbox::send(session, bytes, self.channel, FRAME, frame)?;
        Ok(Outcome::Done { written: 0 })
    }

    fn fill(&mut self, data: &box_platform::Buffers) -> Result<Outcome, Failure> {
        let mut bytes = [0; ENTROPY_BYTES];
        let bytes = &mut bytes[..(data.bytes() as usize).min(ENTROPY_BYTES)];
        random(&mut self.session, &self.data, bytes)?;
        Ok(match data.write(&mut self.ram, 0, bytes) {
            Ok(()) => Outcome::Done {
                written: bytes.len() as u32,
            },
            Err(Fault) => Outcome::Failed,
        })
    }
}

fn port_width(width: native_abi::guest::Width) -> box_platform::Width {
    match width {
        native_abi::guest::Width::Byte => box_platform::Width::Byte,
        native_abi::guest::Width::Word => box_platform::Width::Word,
        native_abi::guest::Width::Long => box_platform::Width::Long,
    }
}
