use core::num::NonZeroU64;

const MAGIC: [u8; 4] = *b"WZLG";
const VERSION: u8 = 1;
pub const HEADER_BYTES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    BlockCommit = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record<'a> {
    pub kind: Kind,
    pub sequence: NonZeroU64,
    pub payload: &'a [u8],
}

impl<'a> Record<'a> {
    pub fn write(self, bytes: &mut [u8]) -> Option<()> {
        let (header, payload) = bytes.split_at_mut_checked(HEADER_BYTES)?;
        let length = u16::try_from(self.payload.len()).ok()?;
        if payload.len() != usize::from(length) {
            return None;
        }
        header[..4].copy_from_slice(&MAGIC);
        header[4] = VERSION;
        header[5] = self.kind as u8;
        header[6..8].copy_from_slice(&length.to_le_bytes());
        header[8..].copy_from_slice(&self.sequence.get().to_le_bytes());
        payload.copy_from_slice(self.payload);
        Some(())
    }

    pub fn read(bytes: &'a [u8]) -> Option<Self> {
        let (header, payload) = bytes.split_at_checked(HEADER_BYTES)?;
        if header[..4] != MAGIC || header[4] != VERSION {
            return None;
        }
        let kind = match header[5] {
            1 => Kind::BlockCommit,
            _ => return None,
        };
        if usize::from(u16::from_le_bytes([header[6], header[7]])) != payload.len() {
            return None;
        }
        let sequence = NonZeroU64::new(u64::from_le_bytes(header[8..].try_into().ok()?))?;
        Some(Self {
            kind,
            sequence,
            payload,
        })
    }
}
