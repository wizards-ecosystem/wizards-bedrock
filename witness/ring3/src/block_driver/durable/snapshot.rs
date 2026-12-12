use checkpoint::{Commit, Error, Head, Medium, SECTORS, Sector};
use native_abi::PAGE_BYTES;
use native_abi::witness::block_write::{BATCH, CONTROL_SECTOR, payload, sector};

use super::super::{STATE_BYTES, STATE_OFFSET};
use super::{Failure, INTENT_BYTES, Operation, Queue, SECTOR_BYTES, journal_page};

const PAGE_SECTORS: usize = PAGE_BYTES / SECTOR_BYTES;
const _: () = assert!(
    SECTORS as u64 <= CONTROL_SECTOR,
    "journal overlaps block receipts"
);

struct Extent<'a>(&'a mut Queue);

impl Medium for Extent<'_> {
    fn read(&mut self, sector: u8) -> Result<Sector, Error> {
        self.0.read_sector(u64::from(sector)).map_err(|_| Error::Io)
    }

    fn write(&mut self, sector: u8, data: &Sector) -> Result<(), Error> {
        if usize::from(sector) >= SECTORS {
            return Err(Error::Capacity);
        }
        self.run(Operation::Write(u64::from(sector), data))
    }

    fn flush(&mut self) -> Result<(), Error> {
        self.run(Operation::Flush)
    }
}

impl Extent<'_> {
    fn run(&mut self, op: Operation<'_>) -> Result<(), Error> {
        let posted = self.0.submit(&[op], true).map_err(|_| Error::Io)?;
        self.0.complete(posted).map_err(|_| Error::Io)
    }
}

fn batch_of(page: &[Sector; PAGE_SECTORS]) -> Result<u16, Failure> {
    let data = page.as_flattened();
    let batch = u16::from_le_bytes([data[0], data[1]]);
    if batch == 0 {
        return Err(Failure::Child);
    }
    for member in 0..BATCH {
        let at = size_of::<u16>() + member * INTENT_BYTES;
        let start = at + size_of::<u64>();
        if data[at..start] != sector(batch, member).to_le_bytes()
            || data[start..start + SECTOR_BYTES] != payload(batch, member)
        {
            return Err(Failure::Child);
        }
    }
    Ok(batch)
}

fn load(
    extent: &mut Extent<'_>,
    page: &mut [Sector; PAGE_SECTORS],
) -> Result<(Head, u16), Failure> {
    match checkpoint::restore(extent, page).map_err(|_| Failure::Child)? {
        Some((head, PAGE_SECTORS)) if head.revision == 1 => {
            let data = page.as_flattened();
            if data[..STATE_OFFSET]
                .iter()
                .chain(&data[STATE_OFFSET + STATE_BYTES..])
                .any(|&b| b != 0)
            {
                return Err(Failure::Child);
            }
            Ok((head, 0))
        }
        Some((head, PAGE_SECTORS)) => Ok((head, batch_of(page)?)),
        _ => Err(Failure::Child),
    }
}

pub(super) fn read_state(queue: &mut Queue) -> Result<(u16, [u8; STATE_BYTES]), Failure> {
    let mut page = [[0; SECTOR_BYTES]; PAGE_SECTORS];
    let mut state = [0; STATE_BYTES];
    let (_, batch) = load(&mut Extent(queue), &mut page)?;
    state.copy_from_slice(&page.as_flattened()[STATE_OFFSET..STATE_OFFSET + STATE_BYTES]);
    Ok((batch, state))
}

pub(super) fn save(queue: &mut Queue, batch: u16) -> Result<(), Failure> {
    let mut extent = Extent(queue);
    let mut page = [[0; SECTOR_BYTES]; PAGE_SECTORS];
    let (previous, old) = load(&mut extent, &mut page)?;
    if old == batch {
        let journal = journal_page(batch);
        let mut actual = [0; SECTOR_BYTES];
        for (index, expected) in page.iter().enumerate() {
            journal.read(index * SECTOR_BYTES, &mut actual);
            if actual != *expected {
                return Err(Failure::Child);
            }
        }
        return Ok(());
    }
    if old > batch {
        return Err(Failure::Child);
    }
    journal_page(batch).read(0, page.as_flattened_mut());
    if batch_of(&page)? != batch {
        return Err(Failure::Child);
    }
    let parent = Some(previous);
    let Commit::Published { head, .. } =
        checkpoint::publish(&mut extent, parent, &page).map_err(|_| Failure::Child)?
    else {
        return Err(Failure::Child);
    };
    let replay = checkpoint::publish(&mut extent, parent, &page).map_err(|_| Failure::Child)?;
    if replay != Commit::Replayed(head) {
        return Err(Failure::Child);
    }
    Ok(())
}
