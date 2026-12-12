mod snapshot;

use core::sync::atomic::{Ordering, fence};

use native_abi::witness::block_write::{
    BATCH, CONTROL_SECTOR, FIRST_RECEIPT_SECTOR, PAUSE_REPLACEMENT, decode_receipt, payload,
    receipt, receipt_sector, sector,
};
use witness_rt::Data;

use super::queue::{Operation, Posted, Queue, SECTOR_BYTES};
use super::{COMMITTED, Cut, FINISH, FOUND_RECEIPT, INTENT_BYTES, SHARDS, journal_page, shard};
use crate::boot_program::{Failure, Session};
use crate::handoff;

pub(super) fn run(
    session: &mut Session,
    data: &mut Data,
    queues: &mut [Option<Queue>],
    channel: u64,
    mut acknowledged: u16,
) -> Result<(), Failure> {
    if acknowledged == 0 {
        let mut message = [0; super::RESUME_BYTES];
        acknowledged = resume(queues, &mut message)?;
        handoff::send_packet(session, data, channel, &message, &[])?;
    } else {
        let batch = next(acknowledged)?;
        let intent = Intent::read(batch)?;
        let found = match reconcile(shard(queues, 0)?, acknowledged, batch)? {
            Recovery::Pause => {
                // The interrupted boot holds replacement here until the host kills the VM.
                handoff::read::<0>(session, data, channel)?;
                return Err(Failure::Child);
            }
            Recovery::Committed => {
                flush(queues)?;
                true
            }
            Recovery::Replay => {
                persist(queues, &intent, Cut::None)?;
                false
            }
        };
        let answer = COMMITTED | if found { FOUND_RECEIPT } else { 0 };
        handoff::send(session, data, channel, answer | u64::from(batch), &[])?;
        acknowledged = batch;
    }
    loop {
        let (command, []) = handoff::read(session, data, channel)?;
        if command == FINISH {
            return snapshot::save(shard(queues, 0)?, acknowledged);
        }
        let batch = next(acknowledged)?;
        let cut = Cut::from_command(command);
        if command != cut.tag() | u64::from(batch) {
            return Err(Failure::Child);
        }
        persist(queues, &Intent::read(batch)?, cut)?;
        if cut != Cut::None {
            handoff::send(session, data, channel, command, &[])?;
            handoff::read::<0>(session, data, channel)?;
            return Err(Failure::Child);
        }
        handoff::send(session, data, channel, COMMITTED | u64::from(batch), &[])?;
        acknowledged = batch;
    }
}

fn next(batch: u16) -> Result<u16, Failure> {
    batch.checked_add(1).ok_or(Failure::Child)
}

fn resume(
    queues: &mut [Option<Queue>],
    message: &mut [u8; super::RESUME_BYTES],
) -> Result<u16, Failure> {
    let queue = shard(queues, 0)?;
    let mut batch = 0;
    for lba in FIRST_RECEIPT_SECTOR..FIRST_RECEIPT_SECTOR + 2 {
        if let Some(receipt) = decode_receipt(lba, &queue.read_sector(lba)?) {
            batch = batch.max(receipt);
        }
    }
    let (checkpoint, state) = snapshot::read_state(queue)?;
    message[..2].copy_from_slice(&batch.to_le_bytes());
    message[2..4].copy_from_slice(&checkpoint.to_le_bytes());
    message[4..].copy_from_slice(&state);
    if checkpoint > batch {
        return Err(Failure::Child);
    }
    if batch != 0 {
        let requests: [_; BATCH] = core::array::from_fn(|i| Operation::Read(sector(batch, i)));
        let posted = queue.submit(&requests, true)?;
        queue.complete(posted)?;
        verify_payloads(queue, posted, 0, batch)?;
        flush(queues)?;
    }
    Ok(batch)
}

fn persist(queues: &mut [Option<Queue>], intent: &Intent, cut: Cut) -> Result<(), Failure> {
    write_payloads(queues, intent, cut == Cut::Data)?;
    if cut == Cut::Data {
        return Ok(());
    }
    flush(queues)?;
    let queue = shard(queues, 0)?;
    let posted = queue.submit(
        &[Operation::Write(
            receipt_sector(intent.batch),
            &receipt(intent.batch),
        )],
        true,
    )?;
    queue.complete(posted)?;
    if cut != Cut::Receipt {
        flush(queues)?;
    }
    if cut == Cut::Committed {
        snapshot::save(shard(queues, 0)?, intent.batch)?;
    }
    Ok(())
}

fn write_payloads(
    queues: &mut [Option<Queue>],
    intent: &Intent,
    leave_outstanding: bool,
) -> Result<(), Failure> {
    for first in (0..BATCH).step_by(queues.len()) {
        let count = queues.len().min(BATCH - first);
        let wait = !leave_outstanding || first + count < BATCH;
        let mut posted = [None; SHARDS];
        for (index, slot) in posted[..count].iter_mut().enumerate() {
            let (lba, payload) = intent.member(first + index)?;
            let queue = shard(queues, index)?;
            *slot = Some(queue.submit(&[Operation::Write(lba, &payload)], wait)?);
        }
        if wait {
            for (index, posted) in posted.into_iter().take(count).enumerate() {
                shard(queues, index)?.complete(posted.ok_or(Failure::Child)?)?;
            }
        }
    }
    Ok(())
}

fn flush(queues: &mut [Option<Queue>]) -> Result<(), Failure> {
    let queue = shard(queues, 0)?;
    let posted = queue.submit(&[Operation::Flush], true)?;
    queue.complete(posted)
}

enum Recovery {
    Pause,
    Committed,
    Replay,
}

// The old generation is fenced. Read both possible outcomes together before writing anything.
fn reconcile(queue: &mut Queue, previous: u16, pending: u16) -> Result<Recovery, Failure> {
    const DATA: usize = 3;
    let mut reads = [Operation::Read(CONTROL_SECTOR); DATA + BATCH * 2];
    reads[1] = Operation::Read(receipt_sector(previous));
    reads[2] = Operation::Read(receipt_sector(pending));
    for member in 0..BATCH {
        reads[DATA + member] = Operation::Read(sector(previous, member));
        reads[DATA + BATCH + member] = Operation::Read(sector(pending, member));
    }
    let posted = queue.submit(&reads, true)?;
    queue.complete(posted)?;
    let control = queue.read_member(posted, 0)?;
    if control == PAUSE_REPLACEMENT {
        return Ok(Recovery::Pause);
    }
    if control != [0; SECTOR_BYTES] {
        return Err(Failure::Child);
    }
    queue.read_data(posted, 1, &receipt(previous))?;
    verify_payloads(queue, posted, DATA, previous)?;
    match decode_receipt(receipt_sector(pending), &queue.read_member(posted, 2)?) {
        Some(batch) if batch == pending => {
            verify_payloads(queue, posted, DATA + BATCH, pending)?;
            Ok(Recovery::Committed)
        }
        Some(batch) if batch > pending => Err(Failure::Child),
        _ => Ok(Recovery::Replay),
    }
}

fn verify_payloads(queue: &Queue, posted: Posted, first: usize, batch: u16) -> Result<(), Failure> {
    for member in 0..BATCH {
        queue.read_data(posted, first + member, &payload(batch, member))?;
    }
    Ok(())
}

struct Intent {
    page: Data,
    batch: u16,
}

impl Intent {
    fn read(batch: u16) -> Result<Self, Failure> {
        let page = journal_page(batch);
        fence(Ordering::Acquire);
        if page.read_u16(0) != batch {
            return Err(Failure::Child);
        }
        Ok(Self { page, batch })
    }

    fn member(&self, member: usize) -> Result<(u64, [u8; SECTOR_BYTES]), Failure> {
        let offset = size_of::<u16>() + member * INTENT_BYTES;
        let mut lba = [0; size_of::<u64>()];
        let mut bytes = [0; SECTOR_BYTES];
        self.page.read(offset, &mut lba);
        self.page.read(offset + lba.len(), &mut bytes);
        let lba = u64::from_le_bytes(lba);
        if lba != sector(self.batch, member) || bytes != payload(self.batch, member) {
            return Err(Failure::Child);
        }
        Ok((lba, bytes))
    }
}
