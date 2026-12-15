use crate::{BlockTransfer, TransferError};

pub const STORE_SCRATCH_BYTES: u64 = 16 * 1024 * 1024;
pub const STORE_SCRATCH_SERIAL: &str = "BEDROCK-STORE";
pub const WORLD_STORE_OWNER: [u8; 32] = [0x57; 32];
const FIRST_BYTE: u64 = 1024 * 1024;
const PARTITION_BYTES: u64 = 14 * 1024 * 1024;
const MBR_BYTES: usize = 512;
const PARTITION_TYPE: u8 = 0x7f;
const PROVISIONED: &[u8] = b"BEDROCK-STORE-V1";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum StoreStep {
    Publish = 1,
    Reassign = 2,
    Reopen = 3,
    Serve = 4,
    Worlds = 5,
}

impl StoreStep {
    pub fn decode(step: u8) -> Option<Self> {
        [
            Self::Publish,
            Self::Reassign,
            Self::Reopen,
            Self::Serve,
            Self::Worlds,
        ]
        .into_iter()
        .find(|&candidate| candidate as u8 == step)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StorePartition {
    first_lba: u64,
    end_lba: u64,
    block_bytes: u32,
}

impl StorePartition {
    pub fn mbr(block_bytes: u32) -> Option<[u8; MBR_BYTES]> {
        if !matches!(block_bytes, 512 | 4096) {
            return None;
        }
        let block_bytes = u64::from(block_bytes);
        let first = u32::try_from(FIRST_BYTE / block_bytes).ok()?;
        let count = u32::try_from(PARTITION_BYTES / block_bytes).ok()?;
        let mut mbr = [0; MBR_BYTES];
        mbr[..PROVISIONED.len()].copy_from_slice(PROVISIONED);
        mbr[450] = PARTITION_TYPE;
        mbr[454..458].copy_from_slice(&first.to_le_bytes());
        mbr[458..462].copy_from_slice(&count.to_le_bytes());
        mbr[510..512].copy_from_slice(&[0x55, 0xaa]);
        Some(mbr)
    }

    pub fn parse(mbr: &[u8; MBR_BYTES], namespace_blocks: u64, block_bytes: u32) -> Option<Self> {
        if mbr != &Self::mbr(block_bytes)?
            || namespace_blocks.checked_mul(u64::from(block_bytes)) != Some(STORE_SCRATCH_BYTES)
        {
            return None;
        }
        let first_lba = u32::from_le_bytes(mbr[454..458].try_into().ok()?).into();
        let count = u64::from(u32::from_le_bytes(mbr[458..462].try_into().ok()?));
        Some(Self {
            first_lba,
            end_lba: first_lba + count,
            block_bytes,
        })
    }

    pub fn blocks(&self, bytes: usize) -> u64 {
        let bytes = bytes as u64;
        if bytes == 0 || !bytes.is_multiple_of(u64::from(self.block_bytes)) {
            return 0;
        }
        (self.end_lba - self.first_lba) * u64::from(self.block_bytes) / bytes
    }

    pub fn transfer(&self, block: u64, bytes: usize) -> Result<BlockTransfer, TransferError> {
        if block >= self.blocks(bytes) {
            return Err(TransferError::OutsideNamespace);
        }
        let block_bytes = u64::from(self.block_bytes);
        let count =
            u32::try_from(bytes as u64 / block_bytes).map_err(|_| TransferError::TooManyBlocks)?;
        let lba = self.first_lba + block * u64::from(count);
        BlockTransfer::new(lba, count, self.end_lba, block_bytes, bytes as u64)
    }
}
