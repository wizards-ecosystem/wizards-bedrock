use acpi_tables::{DmaHandoff, Sdt};

pub(crate) const DMA_HANDOFF_FILE: &str = "dma-handoff.bin";
pub(crate) const BLOCK_SCRATCH_FILE: &str = "block-scratch.bin";

pub(crate) fn dma_handoff_table() -> [u8; DmaHandoff::LEN] {
    let mut body = [0; 4];
    body[2..].copy_from_slice(&DmaHandoff::REQUIRED_FLAGS.to_le_bytes());
    table(Sdt::DMA_HANDOFF, body)
}

pub(crate) fn block_scratch_table() -> [u8; Sdt::LEN + 4] {
    table(Sdt::BLOCK_SCRATCH, [2, 0, 0, 0])
}

pub(crate) fn nvme_scratch_table(step: u8) -> [u8; Sdt::LEN + 4] {
    table(Sdt::NVME_SCRATCH, [0, 5, 0, step])
}

fn table<const N: usize>(signature: [u8; 4], body: [u8; 4]) -> [u8; N] {
    let mut table = [0u8; N];
    table[0..4].copy_from_slice(&signature);
    table[4..8].copy_from_slice(&(N as u32).to_le_bytes());
    table[8] = 1;
    table[10..16].copy_from_slice(b"WIZARD");
    table[16..24].copy_from_slice(b"BEDROCK ");
    table[24..28].copy_from_slice(&1u32.to_le_bytes());
    table[28..32].copy_from_slice(b"WZRD");
    table[32..36].copy_from_slice(&1u32.to_le_bytes());
    table[Sdt::LEN..Sdt::LEN + 4].copy_from_slice(&body);
    table[9] = 0u8.wrapping_sub(table.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)));
    table
}
