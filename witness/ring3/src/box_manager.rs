use box_order::{Key, Order, Refusal, Verb, Verifier};
use native_abi::ring::{Opcode, Submission, status};
use native_abi::witness::boxes::{Reason, Report, read_step};
use native_abi::{PAGE_BYTES, wait, witness};
use witness_rt::Entry;

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES};
use crate::box_media::{self, Media};
use crate::box_monitor::{self, ADDRESS, RAM_BYTES, SETUP_BYTES, Setup, VIEWS};
use crate::mailbox::{self, CHECKPOINT, CONSOLE, FRAME, MAIL_BYTES, POWERED_OFF, Patience};
use crate::packet::send_packet;
use crate::worlds::{CHILD_FRAMES, create_world, retire_world, usage};
use crate::{MILLISECOND, MONITOR, box_network, uptime};

const BOXES: usize = 12;
const LINE_BYTES: usize = 160;
// Page tables, the monitor's own image and stack, and the kernel's records of a box.
const OVERHEAD_FRAMES: u32 = 1024;
// What the manager keeps of its own memory, since every report takes some.
const SPARE_FRAMES: u64 = 1024;
// How long a box may take to answer what it was asked, a cold boot being the slowest answer.
const ANSWER_NS: u64 = 90_000 * MILLISECOND;
// Messages one sender may have served before the next sender's turn.
const TURN: usize = 32;
// Console lines after which a box's turn ends, and the most shown of one message.
const LINES: usize = 32;

const BROADCAST: [u8; 6] = [0xff; 6];
const HEADER_BYTES: usize = 14;
const IPV4: [u8; 2] = [0x08, 0x00];
const ARP: [u8; 2] = [0x08, 0x06];
const ARP_SENDER: usize = HEADER_BYTES + 8;
const ARP_TARGET: usize = HEADER_BYTES + 18;

struct Running {
    subject: u16,
    group: u32,
    world: u64,
    channel: u64,
    // Commands typed into the box and not answered yet.
    unanswered: u32,
    boots: u32,
    identities: u32,
    line: [u8; LINE_BYTES],
    filled: usize,
}

impl Running {
    // What the network calls this box. Its guest only knows the address every guest has.
    fn address(&self) -> [u8; 6] {
        let [high, low] = self.subject.to_be_bytes();
        let mut address = ADDRESS;
        address[4..].copy_from_slice(&[high, low]);
        address
    }

    fn push(&mut self, byte: u8) -> bool {
        match byte {
            b'\n' => return true,
            b'\r' => {}
            _ => {
                if let Some(slot) = self.line.get_mut(self.filled) {
                    *slot = byte;
                    self.filled += 1;
                }
            }
        }
        false
    }
}

struct Manager {
    program: BootProgram,
    media: Media,
    network: u64,
    witness: u64,
    boxes: [Option<Running>; BOXES],
    // The first box as it was before any order reached it, and so nobody's.
    image: Option<u64>,
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    let media = box_media::load(&mut program)?;
    let network = box_network::connect(&mut program)?;
    let witness = create_world(&mut program, CHILD_FRAMES, 2)?;
    let mut verifier = Verifier::new(Key::new(media.header.key));
    let mut manager = Manager {
        program,
        media,
        network,
        witness,
        boxes: [const { None }; BOXES],
        image: None,
    };
    for index in 0..manager.media.header.steps {
        let step = box_media::step(index);
        let (signed, text) = read_step(&step).ok_or(Failure::Image)?;
        let refused = match verifier.admit(signed) {
            Ok(order) => manager.carry_out(order, text)?.err(),
            Err(Refusal::Unproven) => Some(Reason::Unproven),
            Err(Refusal::Malformed) => Some(Reason::Malformed),
            Err(Refusal::Replayed) => Some(Reason::Replayed),
        };
        if let Some(reason) = refused {
            manager.report(Report::Refused {
                reason,
                step: index,
            })?;
        }
    }
    Ok(witness::SUPERVISOR_AGREED)
}

impl Manager {
    fn carry_out(&mut self, order: Order, text: &[u8]) -> Result<Result<(), Reason>, Failure> {
        let Order {
            subject,
            group,
            verb,
            ..
        } = order;
        let found = self.find(subject);
        let slot = match (verb, found) {
            (Verb::Start | Verb::Clone { .. }, None) => {
                let Some(free) = self.boxes.iter().position(Option::is_none) else {
                    return Ok(Err(Reason::Unfit));
                };
                free
            }
            (Verb::Stop | Verb::Kill, Some(slot)) => {
                if !self.belongs(slot, group) {
                    return Ok(Err(Reason::ForeignGroup));
                }
                slot
            }
            _ => return Ok(Err(Reason::Unfit)),
        };
        match verb {
            Verb::Start => {
                if let Err(reason) = self.start(slot, subject, group)? {
                    self.discard(slot)?;
                    return Ok(Err(reason));
                }
                self.enter(slot, text)?;
            }
            Verb::Clone { from } => {
                let source = match from.map(|from| self.find(from)) {
                    None => None,
                    Some(Some(source)) if self.belongs(source, group) => Some(source),
                    Some(Some(_)) => return Ok(Err(Reason::ForeignGroup)),
                    Some(None) => return Ok(Err(Reason::Unfit)),
                };
                if let Err(reason) = self.clone_box(slot, source, subject, group)? {
                    self.discard(slot)?;
                    return Ok(Err(reason));
                }
                self.enter(slot, text)?;
            }
            Verb::Stop => {
                self.settle(slot, |running| running.unanswered == 0)?;
                self.enter(slot, b"off\n")?;
                self.settle(slot, |_| false)?;
            }
            Verb::Kill => self.retire(slot, Report::Killed { subject })?,
        }
        Ok(Ok(()))
    }

    fn find(&self, subject: u16) -> Option<usize> {
        self.boxes
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|it| it.subject == subject))
    }

    fn belongs(&self, slot: usize, group: u32) -> bool {
        self.boxes[slot]
            .as_ref()
            .is_some_and(|running| running.group == group)
    }

    fn start(
        &mut self,
        slot: usize,
        subject: u16,
        group: u32,
    ) -> Result<Result<(), Reason>, Failure> {
        if let Err(reason) = unfit(self.launch(slot, subject, group))? {
            return Ok(Err(reason));
        }
        if !self.has_room()? {
            return Ok(Err(Reason::Unfit));
        }
        if self.settle(slot, |running| running.boots != 0)? && self.image.is_none() {
            self.image = match self.capture(slot)? {
                Ok(image) => image,
                Err(reason) => return Ok(Err(reason)),
            };
            if let Some(running) = &self.boxes[slot] {
                let identities = running.identities;
                self.report(Report::Frozen { identities })?;
            }
        }
        Ok(Ok(()))
    }

    fn launch(&mut self, slot: usize, subject: u16, group: u32) -> Result<(), Failure> {
        let header = &self.media.header;
        let setup = Setup {
            wall_seconds: header
                .wall_seconds
                .saturating_add(uptime() / (1_000 * MILLISECOND)),
            sizes: [header.kernel, header.initramfs, header.root],
        };
        let setup: [u8; SETUP_BYTES] = setup.encode();
        let [_, _, (_, root_pages)] = self.media.images;
        let frames = (RAM_BYTES / PAGE_BYTES as u64) as u32 + root_pages + OVERHEAD_FRAMES;
        let world = create_world(&mut self.program, frames, 1)?;
        let spawned = self.program.spawn_with_initializer(
            Child {
                world,
                argument: MONITOR,
                stack_pages: box_monitor::STACK_PAGES,
                grants: None,
            },
            true,
            &self.media.views(VIEWS),
        );
        let (process, channel) = match spawned {
            Ok(spawned) => spawned,
            Err(failure) => {
                retire_world(&mut self.program, world)?;
                return Err(failure);
            }
        };
        self.admit(slot, subject, group, world, channel);
        self.program.handle(Opcode::Close, process)?;
        let (session, data) = (&mut self.program.session, &mut self.program.data);
        send_packet(session, data, channel, &setup, &[])
    }

    fn admit(&mut self, slot: usize, subject: u16, group: u32, world: u64, channel: u64) {
        self.boxes[slot] = Some(Running {
            subject,
            group,
            world,
            channel,
            unanswered: 0,
            boots: 0,
            identities: 0,
            line: [0; LINE_BYTES],
            filled: 0,
        });
    }

    // Copies the box in `source`, or the first image without one.
    fn clone_box(
        &mut self,
        slot: usize,
        source: Option<usize>,
        subject: u16,
        group: u32,
    ) -> Result<Result<(), Reason>, Failure> {
        let mut image = self.image;
        if let Some(source) = source {
            // Between commands, so the copy does not repeat one under way.
            self.settle(source, |running| running.unanswered == 0)?;
            image = match self.capture(source)? {
                Ok(None) => return Ok(Ok(())),
                Ok(image) => image,
                Err(reason) => return Ok(Err(reason)),
            };
        }
        let Some(image) = image else {
            return Ok(Err(Reason::Unfit));
        };
        let cloned = self.instantiate(slot, image, subject, group);
        if source.is_some() {
            self.program.handle(Opcode::Close, image)?;
        }
        match cloned {
            Err(Failure::Refused(Opcode::WorldClone, code)) if !is_shortage(code) => {
                let Some(source) = source else {
                    return Ok(Err(Reason::Unfit));
                };
                self.crash(source, code)?;
                Ok(Ok(()))
            }
            Ok(()) if !self.has_room()? => Ok(Err(Reason::Unfit)),
            cloned => unfit(cloned),
        }
    }

    fn instantiate(
        &mut self,
        slot: usize,
        image: u64,
        subject: u16,
        group: u32,
    ) -> Result<(), Failure> {
        let pair = self.program.session.simple(Opcode::ChannelCreate, 0)?;
        let copy = self.program.session.submit(Submission {
            handle: image,
            second: pair.extra,
            ..Submission::simple(Opcode::WorldClone, 0, 0)
        });
        match copy {
            Ok(copy) => {
                self.admit(slot, subject, group, copy.value, pair.value);
                Ok(())
            }
            Err(failure) => {
                for endpoint in [pair.value, pair.extra] {
                    let _ = self.program.handle(Opcode::Close, endpoint);
                }
                Err(failure)
            }
        }
    }

    fn has_room(&mut self) -> Result<bool, Failure> {
        let (reserved, used) = usage(&mut self.program, 0)?;
        Ok(reserved.saturating_sub(used) >= SPARE_FRAMES)
    }

    // Freezes the box where its monitor stops for it, takes an image and lets it go on. Answers
    // no image for a box that ended instead.
    fn capture(&mut self, slot: usize) -> Result<Result<Option<u64>, Reason>, Failure> {
        let deadline = uptime().saturating_add(ANSWER_NS);
        let mut asked = false;
        while let Some(&Running { world, channel, .. }) = self.boxes[slot].as_ref() {
            if !asked {
                asked = post(&mut self.program, channel, CHECKPOINT, &[])?;
            }
            if asked {
                match self.program.handle(Opcode::WorldFreeze, world) {
                    Ok(_) => {
                        let image = self.program.handle(Opcode::WorldSnapshot, world);
                        self.program.handle(Opcode::WorldResume, world)?;
                        match unfit(image) {
                            Ok(Ok(image)) => {
                                if self.has_room()? {
                                    return Ok(Ok(Some(image.value)));
                                }
                                self.program.handle(Opcode::Close, image.value)?;
                                return Ok(Err(Reason::Unfit));
                            }
                            Ok(Err(reason)) => return Ok(Err(reason)),
                            Err(Failure::Refused(_, code)) => self.crash(slot, code)?,
                            Err(failure) => return Err(failure),
                        }
                    }
                    Err(Failure::Refused(Opcode::WorldFreeze, status::BUSY)) => {}
                    Err(Failure::Refused(Opcode::WorldFreeze, code)) => self.crash(slot, code)?,
                    Err(failure) => return Err(failure),
                }
            }
            if uptime() > deadline {
                self.crash(slot, status::TIMED_OUT)?;
            }
            self.sweep()?;
            self.pause()?;
        }
        Ok(Ok(None))
    }

    // Types commands, each a line, into the box's console.
    fn enter(&mut self, slot: usize, text: &[u8]) -> Result<(), Failure> {
        let deadline = uptime().saturating_add(ANSWER_NS);
        while !text.is_empty()
            && let Some(running) = &mut self.boxes[slot]
        {
            if post(&mut self.program, running.channel, CONSOLE, text)? {
                running.unanswered += text.iter().filter(|&&byte| byte == b'\n').count() as u32;
                break;
            }
            if uptime() > deadline {
                self.crash(slot, status::TIMED_OUT)?;
            }
            self.sweep()?;
            self.pause()?;
        }
        Ok(())
    }

    // Serves every box until this one is done or gone; answers whether it is still there.
    fn settle(&mut self, slot: usize, done: impl Fn(&Running) -> bool) -> Result<bool, Failure> {
        let deadline = uptime().saturating_add(ANSWER_NS);
        while let Some(running) = &self.boxes[slot] {
            if done(running) {
                return Ok(true);
            }
            if uptime() > deadline {
                self.crash(slot, status::TIMED_OUT)?;
            } else if !self.sweep()? {
                self.pause()?;
            }
        }
        Ok(false)
    }

    fn pause(&mut self) -> Result<(), Failure> {
        let timer = Submission::simple(Opcode::Timer, 0, MILLISECOND);
        self.program.session.submit(timer).map(|_| ())
    }

    fn crash(&mut self, slot: usize, detail: u32) -> Result<(), Failure> {
        let Some(subject) = self.boxes[slot].as_ref().map(|running| running.subject) else {
            return Ok(());
        };
        self.retire(slot, Report::Crashed { subject, detail })
    }

    fn retire(&mut self, slot: usize, report: Report) -> Result<(), Failure> {
        self.discard(slot)?;
        self.report(report)
    }

    fn discard(&mut self, slot: usize) -> Result<(), Failure> {
        if let Some(running) = self.boxes[slot].take() {
            retire_world(&mut self.program, running.world)?;
            self.program.handle(Opcode::Close, running.channel)?;
        }
        Ok(())
    }

    // A program whose exit status is the report, since the kernel writes that to the boot record.
    fn report(&mut self, report: Report) -> Result<(), Failure> {
        let process = self.program.spawn(Child {
            world: self.witness,
            argument: report.encode(),
            stack_pages: STACK_PAGES,
            grants: None,
        })?;
        if self.program.wait(process)? != (wait::EXITED, report.encode()) {
            return Err(Failure::Child);
        }
        Ok(())
    }

    // Takes what the network and every box have sent; answers whether there was anything.
    fn sweep(&mut self) -> Result<bool, Failure> {
        let mut busy = false;
        let mut mail = [0; MAIL_BYTES];
        for _ in 0..TURN {
            let (session, data) = (&mut self.program.session, &mut self.program.data);
            let received =
                mailbox::receive(session, data, self.network, Patience::Poll, &mut mail)?;
            let Some((FRAME, _)) = received else { break };
            let length = received.map_or(0, |(_, frame)| frame.len());
            self.route(&mut mail[1..=length])?;
            busy = true;
        }
        for slot in 0..BOXES {
            let mut lines = 0;
            for _ in 0..TURN {
                if lines >= LINES {
                    break;
                }
                let Some(&Running {
                    subject, channel, ..
                }) = self.boxes[slot].as_ref()
                else {
                    break;
                };
                let (session, data) = (&mut self.program.session, &mut self.program.data);
                let received = mailbox::receive(session, data, channel, Patience::Poll, &mut mail);
                let (kind, length) = match received {
                    Ok(None) => break,
                    Ok(Some((kind, bytes))) => (kind, bytes.len()),
                    Err(Failure::Refused(Opcode::ChannelRead, code)) => {
                        self.crash(slot, code)?;
                        break;
                    }
                    Err(failure) => return Err(failure),
                };
                busy = true;
                match kind {
                    FRAME => self.send_out(slot, &mut mail[1..=length])?,
                    CONSOLE => lines += self.read_console(slot, &mail[1..=length])?,
                    POWERED_OFF => {
                        let boots = self.boxes[slot].as_ref().map_or(0, |it| it.boots);
                        self.retire(slot, Report::Ended { subject, boots })?;
                    }
                    _ => self.crash(slot, status::DENIED)?,
                }
            }
        }
        Ok(busy)
    }

    // A box sends only as itself, and only the protocols whose addresses are rewritten here.
    fn send_out(&mut self, slot: usize, frame: &mut [u8]) -> Result<(), Failure> {
        let Some(address) = self.boxes[slot].as_ref().map(Running::address) else {
            return Ok(());
        };
        if frame.get(6..12) != Some(ADDRESS.as_slice()) || !translate(frame, 6, ARP_SENDER, address)
        {
            return Ok(());
        }
        let (session, data) = (&mut self.program.session, &mut self.program.data);
        mailbox::send(session, data, self.network, FRAME, frame).map(|_| ())
    }

    // A full box loses the frame, as a full switch port does.
    fn route(&mut self, frame: &mut [u8]) -> Result<(), Failure> {
        let Some(&target) = frame.first_chunk::<6>() else {
            return Ok(());
        };
        for running in self.boxes.iter().flatten() {
            if target == BROADCAST {
                if ![IPV4, ARP]
                    .iter()
                    .any(|kind| frame.get(12..14) == Some(kind))
                {
                    return Ok(());
                }
            } else if target != running.address() || !translate(frame, 0, ARP_TARGET, ADDRESS) {
                continue;
            }
            post(&mut self.program, running.channel, FRAME, frame)?;
            if target != BROADCAST {
                break;
            }
        }
        Ok(())
    }

    // Answers how many lines the bytes ended.
    fn read_console(&mut self, slot: usize, bytes: &[u8]) -> Result<usize, Failure> {
        let mut lines = 0;
        for &byte in bytes {
            let Some(running) = &mut self.boxes[slot] else {
                break;
            };
            if !running.push(byte) {
                continue;
            }
            lines += 1;
            let line = running.line;
            let filled = core::mem::take(&mut running.filled);
            let Ok(line) = core::str::from_utf8(&line[..filled]) else {
                continue;
            };
            if lines <= LINES {
                self.show(line)?;
            }
            if let Some(answer) = line.strip_prefix("box: ") {
                self.read_answer(slot, answer)?;
            }
        }
        Ok(lines)
    }

    fn show(&mut self, line: &str) -> Result<(), Failure> {
        let Some(console) = self.program.grants.console else {
            return Ok(());
        };
        let mut text = [b'\n'; LINE_BYTES + 1];
        text[..line.len()].copy_from_slice(line.as_bytes());
        let text = &text[..=line.len()];
        self.program.data.write(0, text);
        let request = Submission::about(Opcode::WriteConsole, 0, console, 0);
        self.program
            .session
            .submit(request.bytes(0, 0, text.len() as u32))
            .map(|_| ())
    }

    // What a guest says of itself is a witness for the check. No authority follows from it.
    fn read_answer(&mut self, slot: usize, answer: &str) -> Result<(), Failure> {
        let Some(running) = &mut self.boxes[slot] else {
            return Ok(());
        };
        let subject = running.subject;
        let mut words = answer.split(' ');
        let said = (words.next().unwrap_or_default(), words.next());
        if said.0 == "ready" {
            running.boots = running.boots.saturating_add(1);
            if running.boots > 1 {
                return Ok(());
            }
            return self.report(Report::Ready { subject });
        }
        // An answer to no command earns no report, since each one costs a process.
        let Some(unanswered) = running.unanswered.checked_sub(1) else {
            return Ok(());
        };
        running.unanswered = unanswered;
        let report = match said {
            ("off", None) => return Ok(()),
            ("id", Some(identity)) => {
                running.identities += 1;
                match hex_word(identity, 0) {
                    Some(prefix) => Report::Identity { subject, prefix },
                    None => Report::Failed { subject },
                }
            }
            ("net", Some("ok")) => Report::Network { subject },
            ("run", Some("ok")) => Report::Ran { subject },
            ("reseed", Some("yes")) => Report::Reseeded { subject },
            ("disk", Some(digest)) if words.next() == Some("ok") => {
                for index in 0..8 {
                    let Some(word) = hex_word(digest, index) else {
                        return self.report(Report::Failed { subject });
                    };
                    self.report(Report::Disk {
                        index: index as u16,
                        word,
                    })?;
                }
                return Ok(());
            }
            _ => Report::Failed { subject },
        };
        self.report(report)
    }
}

// Answers false when a box did not take the message. The next sweep retires one that has ended.
fn post(program: &mut BootProgram, to: u64, kind: u8, bytes: &[u8]) -> Result<bool, Failure> {
    match mailbox::send(&mut program.session, &mut program.data, to, kind, bytes) {
        Err(Failure::Refused(Opcode::ChannelWrite, _)) => Ok(false),
        sent => sent,
    }
}

const fn is_shortage(code: u32) -> bool {
    matches!(
        code,
        status::NO_MEMORY | status::NO_QUOTA | status::NO_HANDLE_SLOT | status::LIMIT
    )
}

// A shortage refuses the order that met it and leaves every box as it was.
fn unfit<T>(result: Result<T, Failure>) -> Result<Result<T, Reason>, Failure> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(Failure::Refused(_, code)) if is_shortage(code) => Ok(Err(Reason::Unfit)),
        Err(failure) => Err(failure),
    }
}

fn hex_word(text: &str, index: usize) -> Option<u32> {
    u32::from_str_radix(text.get(index * 8..index * 8 + 8)?, 16).ok()
}

// Puts `address` in place of the one at `at`, in the Ethernet header and in the ARP body.
fn translate(frame: &mut [u8], at: usize, arp_at: usize, address: [u8; 6]) -> bool {
    let Some(kind) = frame.get(12..HEADER_BYTES) else {
        return false;
    };
    let arp = kind == ARP;
    if !arp && kind != IPV4 {
        return false;
    }
    if arp {
        let Some(field) = frame.get_mut(arp_at..arp_at + 6) else {
            return false;
        };
        field.copy_from_slice(&address);
    }
    frame[at..at + 6].copy_from_slice(&address);
    true
}
