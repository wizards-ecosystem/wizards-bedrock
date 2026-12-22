use core::fmt::{self, Write as _};

use bedrock_sha256::digest;

use crate::SingleLine;

const MAGIC: [u8; 8] = *b"WZPANIC\0";
const VERSION: u32 = 1;

// The digest covers every byte from the magic to the end of the text.
const MAGIC_AT: usize = 32;
const VERSION_AT: usize = 40;
const LENGTH_AT: usize = 44;
const SEQUENCE_AT: usize = 48;
const TEXT_AT: usize = 56;

const fn is_text(byte: u8) -> bool {
    matches!(byte, b' '..=b'~')
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stored<'region> {
    pub sequence: u64,
    pub text: &'region str,
}

impl<'region> Stored<'region> {
    // `None` for anything but a complete record, since the bytes may come from anywhere.
    pub fn read(region: &'region [u8]) -> Option<Self> {
        if field(region, MAGIC_AT)? != MAGIC
            || u32::from_le_bytes(field(region, VERSION_AT)?) != VERSION
        {
            return None;
        }
        let length = usize::try_from(u32::from_le_bytes(field(region, LENGTH_AT)?)).ok()?;
        let end = TEXT_AT.checked_add(length)?;
        let covered = region.get(MAGIC_AT..end)?;
        if field(region, 0)? != digest(covered) {
            return None;
        }
        let text = region.get(TEXT_AT..end)?;
        if text.is_empty() || !text.iter().copied().all(is_text) {
            return None;
        }
        Some(Self {
            sequence: u64::from_le_bytes(field(region, SEQUENCE_AT)?),
            text: core::str::from_utf8(text).ok()?,
        })
    }
}

fn field<const N: usize>(region: &[u8], at: usize) -> Option<[u8; N]> {
    region.get(at..)?.first_chunk().copied()
}

// Text past the end of the region is cut. The digest goes in last, so a store that stops early
// leaves no record.
#[must_use = "a refused store left no record"]
pub fn store(region: &mut [u8], sequence: u64, thread: &str, body: impl fmt::Display) -> bool {
    let Some((header, text)) = region.split_first_chunk_mut::<TEXT_AT>() else {
        return false;
    };
    let mut writer = Bounded {
        into: text,
        length: 0,
    };
    let _ = write!(SingleLine::new(&mut writer), "thread '{thread}': {body}");
    let Ok(length) = u32::try_from(writer.length) else {
        return false;
    };
    let end = TEXT_AT + writer.length;
    header[MAGIC_AT..VERSION_AT].copy_from_slice(&MAGIC);
    header[VERSION_AT..LENGTH_AT].copy_from_slice(&VERSION.to_le_bytes());
    header[LENGTH_AT..SEQUENCE_AT].copy_from_slice(&length.to_le_bytes());
    header[SEQUENCE_AT..TEXT_AT].copy_from_slice(&sequence.to_le_bytes());
    let covered = digest(&region[MAGIC_AT..end]);
    region[..MAGIC_AT].copy_from_slice(&covered);
    true
}

struct Bounded<'region> {
    into: &'region mut [u8],
    length: usize,
}

impl fmt::Write for Bounded<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for character in text.chars() {
            let slot = self.into.get_mut(self.length).ok_or(fmt::Error)?;
            *slot = u8::try_from(character)
                .ok()
                .filter(|byte| is_text(*byte))
                .unwrap_or(b'?');
            self.length += 1;
        }
        Ok(())
    }
}
