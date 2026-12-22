use virtio_queue::SECTOR_BYTES;
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

use crate::buffers::Buffers;

#[verus_verify]
pub const IDENTITY_BYTES: usize = 20;

#[verus_verify]
pub(crate) const STATUS_ERROR: u8 = 1;
#[verus_verify]
const STATUS_UNSUPPORTED: u8 = 2;

#[verus_verify]
const READ: u32 = 0;
#[verus_verify]
const WRITE: u32 = 1;
#[verus_verify]
const FLUSH: u32 = 4;
#[verus_verify]
const IDENTIFY: u32 = 8;

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockAccess {
    ReadOnly,
    ReadWrite,
}

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockOperation {
    Read { sector: u64, sectors: u32 },
    Write { sector: u64, sectors: u32 },
    Flush,
    Identify,
}

verus! {

// Whole sectors inside the disk, for exactly the bytes that go with them.
pub(crate) open spec fn inside(sector: u64, count: u32, bytes: u32, sectors: u64) -> bool {
    &&& count > 0
    &&& bytes == count * SECTOR_BYTES
    &&& sector + count <= sectors
}

fn fits(sector: u64, bytes: u32, sectors: u64) -> (r: Option<u32>)
    ensures
        r matches Some(count) ==> inside(sector, count, bytes, sectors),
{
    let count = bytes / SECTOR_BYTES;
    if count == 0 || bytes != count * SECTOR_BYTES || sector > sectors || sectors - sector
        < u64::from(count) {
        return None;
    }
    Some(count)
}

// The work a request asks of a disk and the buffers for it, or the status that answers it.
pub(crate) fn block(
    kind: u32,
    sector: u64,
    readable: Buffers,
    writable: Buffers,
    disk: (u64, BlockAccess),
) -> (r: Result<(BlockOperation, Buffers), u8>)
    requires
        readable.wf(),
        writable.wf(),
    ensures
        r matches Ok((operation, data)) ==> data.wf() && match operation {
            BlockOperation::Read { sector, sectors } => {
                data == writable && inside(sector, sectors, data.len(), disk.0)
            },
            BlockOperation::Write { sector, sectors } => {
                &&& data == readable
                &&& inside(sector, sectors, data.len(), disk.0)
                &&& disk.1 == BlockAccess::ReadWrite
            },
            BlockOperation::Flush => data.len() == 0,
            BlockOperation::Identify => data == writable && data.len() >= IDENTITY_BYTES,
        },
{
    let (limit, access) = disk;
    match kind {
        READ => match fits(sector, writable.bytes(), limit) {
            Some(sectors) => Ok((BlockOperation::Read { sector, sectors }, writable)),
            None => Err(STATUS_ERROR),
        },
        WRITE => match (fits(sector, readable.bytes(), limit), access) {
            (Some(sectors), BlockAccess::ReadWrite) => Ok(
                (BlockOperation::Write { sector, sectors }, readable),
            ),
            _ => Err(STATUS_ERROR),
        },
        FLUSH => Ok((BlockOperation::Flush, Buffers::empty())),
        IDENTIFY => if writable.bytes() >= IDENTITY_BYTES as u32 {
            Ok((BlockOperation::Identify, writable))
        } else {
            Err(STATUS_ERROR)
        },
        _ => Err(STATUS_UNSUPPORTED),
    }
}

} // verus!
