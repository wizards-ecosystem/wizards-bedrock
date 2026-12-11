use crate::{AcpiError, Sdt, u16_at, u64_at};

const HEADER_BYTES: usize = Sdt::LEN + 8;
const ALLOCATION_BYTES: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct McfgAllocation {
    pub base: u64,
    pub segment: u16,
    pub first_bus: u8,
    pub last_bus: u8,
}

#[derive(Debug)]
pub struct Mcfg<'table>(&'table [u8]);

impl<'table> Mcfg<'table> {
    pub fn new(table: &'table [u8]) -> Result<Self, AcpiError> {
        let header = Sdt::parse(table)?;
        if header.signature() != Sdt::MCFG {
            return Err(AcpiError::WrongTable {
                expected: Sdt::MCFG,
                found: header.signature(),
            });
        }
        let allocations = table
            .get(HEADER_BYTES..header.length() as usize)
            .filter(|bytes| !bytes.is_empty())
            .ok_or(AcpiError::BadLength(header.length()))?;
        let trailing = allocations.len() % ALLOCATION_BYTES;
        if trailing != 0 {
            return Err(AcpiError::PartialEntry {
                width: ALLOCATION_BYTES,
                trailing,
            });
        }
        Ok(Self(allocations))
    }

    pub fn allocations(&self) -> impl Iterator<Item = McfgAllocation> + '_ {
        self.0.chunks_exact(ALLOCATION_BYTES).filter_map(|entry| {
            Some(McfgAllocation {
                base: u64_at(entry, 0)?,
                segment: u16_at(entry, 8)?,
                first_bus: entry[10],
                last_bus: entry[11],
            })
        })
    }
}
