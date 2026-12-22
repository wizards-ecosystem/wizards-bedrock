use memory_object::snapshot::{self, Origin};
use memory_object::{Extent, ObjectState, RECORDS, Seal};
use native_abi::limits::{PLACEMENT_START, USER_MAPPING_END};
use native_abi::ring::status;
use wost::arch::current::paging::UserAccess;
use wost::mm::pool;
use x86_paging::PAGE_SIZE;

use super::{
    BITS, Backing, Bitmap, HELD, Held, Image, Page, Records, Saved, check_mapping, reserve,
    working_word, working_word_mut,
};
use crate::arena::{Local, Pages};
use crate::memory::{Kind, MemoryObject, Payer, SealRefusal};
use crate::thread::ThreadContext;
use crate::world::archive::{Read, Write};
use crate::world::{self, World, registry};

const WRITABLE: u8 = 1;
const SEALED_READ: u8 = 2;
const SEALED_EXEC: u8 = 3;
const ALIAS: u8 = 4;
const PRIVATE: u8 = 5;
const RING: u8 = 6;
const DATA: u8 = 7;
const TIME: u8 = 8;
const GUARD: u8 = 9;
const RESERVED: u8 = 10;
const SAME_SEAL: u8 = 11;

impl Image {
    pub(crate) fn save(&self, out: &mut impl Write, preceding: Option<&Self>) -> Result<(), u32> {
        let owner = registry::hold(self.owner).ok_or(status::DEAD)?;
        let records = self.records.get(0).ok_or(status::DEAD)?;
        let count = records.0.iter().flatten().count();
        out.u64(self.placement)?;
        out.u8(u8::try_from(count).map_err(|_| status::LIMIT)?)?;
        for (position, record) in records.0.iter().flatten().enumerate() {
            record.save(&owner, &records.0[..position], out, preceding)?;
        }
        for page in words(working_pages(records)) {
            let word = working_word(&self.accessed, page).ok_or(status::DEAD)?;
            out.accessed(word)?;
        }
        let held = self.held.get(0).map_or(&[][..], |held| &held.0);
        out.u8(u8::try_from(held.iter().flatten().count()).map_err(|_| status::LIMIT)?)?;
        for &(_, memory) in held.iter().flatten() {
            let mapped = records.0.iter().position(|record| {
                record.is_some_and(
                    |r| matches!(r.backing, Backing::Object { memory: m, .. } if m == memory),
                )
            });
            if let Some(position) = mapped {
                out.u8(ALIAS)?;
                out.u8(u8::try_from(position).map_err(|_| status::LIMIT)?)?;
            } else {
                out.u8(SEALED_READ)?;
                let object = owner.memories.hold(memory).ok_or(status::DEAD)?;
                out.u32(object.pages())?;
                write_object(&object, out, |_| None)?;
            }
        }
        Ok(())
    }

    pub(crate) fn load(
        context: &mut ThreadContext,
        owner: &World,
        input: &mut impl Read,
        preceding: Option<&Self>,
    ) -> Result<Self, u32> {
        if world::root() != Some(owner.node()) {
            return Err(status::DENIED);
        }
        let placement = input.u64()?;
        let count = usize::from(input.u8()?);
        if !(3..=RECORDS).contains(&count) {
            return Err(status::BAD_BUFFER);
        }
        let mut frames = pool::earmark(context, owner.arena(), Pages::<Records>::frames_for(1))
            .map_err(|_| status::NO_MEMORY)?;
        let mut image = Self {
            owner: owner.node(),
            records: Pages::build(&mut frames, 1),
            accessed: Pages::build(&mut frames, 0),
            held: Pages::EMPTY,
            placement,
        };
        let records = image.records.get_mut(0).ok_or(status::DEAD)?;
        for i in 0..count {
            let (prior, rest) = records.0.split_at_mut(i);
            let slot = rest.first_mut().ok_or(status::BAD_BUFFER)?;
            *slot = Some(Saved::load(context, owner, input, prior, preceding)?);
        }
        let pages = working_pages(records);
        image.shared_addresses()?;
        let blocks = u32::try_from(pages.div_ceil(BITS)).map_err(|_| status::LIMIT)?;
        let mut frames = pool::earmark(context, owner.arena(), Pages::<Bitmap>::frames_for(blocks))
            .map_err(|_| status::NO_MEMORY)?;
        image.accessed = Pages::build(&mut frames, blocks);
        for page in words(pages) {
            let word = working_word_mut(&mut image.accessed, page).ok_or(status::BAD_BUFFER)?;
            *word = input.u64()?;
            if !snapshot::valid_word(*word, pages - page) {
                return Err(status::BAD_BUFFER);
            }
        }
        image.load_held(context, owner, input)?;
        Ok(image)
    }

    fn load_held(
        &mut self,
        context: &mut ThreadContext,
        owner: &World,
        input: &mut impl Read,
    ) -> Result<(), u32> {
        let count = usize::from(input.u8()?);
        if count > HELD {
            return Err(status::BAD_BUFFER);
        }
        if count == 0 {
            return Ok(());
        }
        let mut frames = pool::earmark(context, owner.arena(), Pages::<Held>::frames_for(1))
            .map_err(|_| status::NO_MEMORY)?;
        self.held = Pages::build(&mut frames, 1);
        let records = self.records.get(0).ok_or(status::DEAD)?;
        let held = self.held.get_mut(0).ok_or(status::DEAD)?;
        for slot in &mut held.0[..count] {
            let memory = match input.u8()? {
                ALIAS => {
                    let position = usize::from(input.u8()?);
                    let (memory, state) = Saved::alias_object(&records.0, position)?;
                    if state != ObjectState::SealedRead {
                        return Err(status::BAD_BUFFER);
                    }
                    owner.memories.acquire(memory).map_err(|_| status::LIMIT)?;
                    memory
                }
                SEALED_READ => {
                    let pages = input.u32()?;
                    if pages == 0 {
                        return Err(status::BAD_BUFFER);
                    }
                    read_object(
                        context,
                        owner,
                        input,
                        (pages, ObjectState::SealedRead),
                        |_| None,
                    )?
                }
                _ => return Err(status::BAD_BUFFER),
            };
            *slot = Some((memory, memory));
        }
        Ok(())
    }

    pub(crate) fn shared_addresses(&self) -> Result<[u64; 3], u32> {
        let records = self.records.get(0).ok_or(status::DEAD)?;
        let mut addresses = [None; 3];
        for record in records.0.iter().flatten() {
            let Backing::Shared(page) = record.backing else {
                continue;
            };
            let address = record.extent.first() * PAGE_SIZE;
            let access = match page {
                Page::Ring | Page::Data => UserAccess::Write,
                Page::Time => UserAccess::Read,
            };
            if record.access != access
                || record.extent.pages() != 1
                || address < PLACEMENT_START
                || addresses[page as usize].replace(address).is_some()
            {
                return Err(status::BAD_BUFFER);
            }
        }
        match addresses {
            [Some(ring), Some(data), Some(time)] => Ok([ring, data, time]),
            _ => Err(status::BAD_BUFFER),
        }
    }
}

fn working_pages(records: &Records) -> u64 {
    records
        .0
        .iter()
        .flatten()
        .map(|record| match record.backing {
            Backing::Object { .. } | Backing::Alias { .. } | Backing::Private(_) => {
                record.extent.pages()
            }
            Backing::Shared(_) | Backing::Guard | Backing::Reserved => 0,
        })
        .sum()
}

fn words(pages: u64) -> impl Iterator<Item = u64> {
    (0..pages).step_by(u64::BITS as usize)
}

impl Saved {
    fn alias_object(
        prior: &[Option<Self>],
        position: usize,
    ) -> Result<(Local<MemoryObject>, ObjectState), u32> {
        let Some(Some(Self {
            backing: Backing::Object { memory, state, .. },
            ..
        })) = prior.get(position).copied()
        else {
            return Err(status::BAD_BUFFER);
        };
        Ok((memory, state))
    }

    fn save(
        &self,
        owner: &World,
        prior: &[Option<Self>],
        out: &mut impl Write,
        preceding: Option<&Image>,
    ) -> Result<(), u32> {
        out.u64(self.extent.first())?;
        out.u64(self.extent.pages())?;
        out.u8(match self.access {
            UserAccess::Read => 1,
            UserAccess::Write => 2,
            UserAccess::Execute => 3,
        })?;
        let mut backing = match self.backing {
            Backing::Alias { position, first } => {
                let (memory, state) = Self::alias_object(prior, position)?;
                Backing::Object {
                    memory,
                    first,
                    state,
                }
            }
            backing => backing,
        };
        if let Backing::Object { memory, first, .. } = backing
            && let Some(position) = prior.iter().position(|previous| {
                previous.is_some_and(
                    |r| matches!(r.backing, Backing::Object { memory: m, .. } if m == memory),
                )
            })
        {
            backing = Backing::Alias { position, first };
        }
        match backing {
            Backing::Object {
                memory,
                first,
                state,
            } => {
                if preceding
                    .and_then(|image| image.sealed_at(self.extent))
                    .is_some_and(|(local, seal)| local == memory && seal.state() == state)
                {
                    out.u8(SAME_SEAL)?;
                    return out.u32(first);
                }
                out.u8(match state {
                    ObjectState::Writable => WRITABLE,
                    ObjectState::SealedRead => SEALED_READ,
                    ObjectState::SealedExec => SEALED_EXEC,
                })?;
                out.u32(first)?;
                let object = owner.memories.hold(memory).ok_or(status::DEAD)?;
                out.u32(object.pages())?;
                write_object(&object, out, |page| place(self.extent, first, page))
            }
            Backing::Alias { position, first } => {
                out.u8(ALIAS)?;
                out.u8(u8::try_from(position).map_err(|_| status::LIMIT)?)?;
                out.u32(first)
            }
            Backing::Private(memory) => {
                out.u8(PRIVATE)?;
                let object = owner.memories.hold(memory).ok_or(status::DEAD)?;
                write_object(&object, out, |page| place(self.extent, 0, page))
            }
            Backing::Shared(Page::Ring) => out.u8(RING),
            Backing::Shared(Page::Data) => out.u8(DATA),
            Backing::Shared(Page::Time) => out.u8(TIME),
            Backing::Guard => out.u8(GUARD),
            Backing::Reserved => out.u8(RESERVED),
        }
    }

    fn load(
        context: &mut ThreadContext,
        owner: &World,
        input: &mut impl Read,
        prior: &[Option<Self>],
        preceding: Option<&Image>,
    ) -> Result<Self, u32> {
        let extent = Extent::new(input.u64()?, input.u64()?).ok_or(status::BAD_BUFFER)?;
        if extent.end() > USER_MAPPING_END / PAGE_SIZE
            || prior
                .last()
                .copied()
                .flatten()
                .is_some_and(|r| r.extent.end() > extent.first())
        {
            return Err(status::BAD_BUFFER);
        }
        let access = match input.u8()? {
            1 => UserAccess::Read,
            2 => UserAccess::Write,
            3 => UserAccess::Execute,
            _ => return Err(status::BAD_BUFFER),
        };
        let backing = match input.u8()? {
            tag @ (WRITABLE | SEALED_READ | SEALED_EXEC) => {
                let state = match tag {
                    WRITABLE => ObjectState::Writable,
                    SEALED_EXEC => ObjectState::SealedExec,
                    _ => ObjectState::SealedRead,
                };
                let first = input.u32()?;
                let pages = input.u32()?;
                check_mapping(extent, access, first, pages, state)?;
                let memory = read_object(context, owner, input, (pages, state), |page| {
                    place(extent, first, page)
                })?;
                Backing::Object {
                    memory,
                    first,
                    state,
                }
            }
            SAME_SEAL => {
                let first = input.u32()?;
                let (memory, seal) = preceding
                    .and_then(|image| image.sealed_at(extent))
                    .ok_or(status::BAD_BUFFER)?;
                let state = seal.state();
                let object = owner.memories.hold(memory).ok_or(status::DEAD)?;
                check_mapping(extent, access, first, object.pages(), state)?;
                owner.memories.acquire(memory).map_err(|_| status::LIMIT)?;
                Backing::Object {
                    memory,
                    first,
                    state,
                }
            }
            ALIAS => {
                let position = usize::from(input.u8()?);
                let first = input.u32()?;
                let (memory, state) = Self::alias_object(prior, position)?;
                let object = owner.memories.hold(memory).ok_or(status::DEAD)?;
                check_mapping(extent, access, first, object.pages(), state)?;
                Backing::Alias { position, first }
            }
            PRIVATE if access == UserAccess::Write && extent.pages() == 1 => {
                Backing::Private(read_object(
                    context,
                    owner,
                    input,
                    (1, ObjectState::SealedRead),
                    |page| place(extent, 0, page),
                )?)
            }
            RING => Backing::Shared(Page::Ring),
            DATA => Backing::Shared(Page::Data),
            TIME => Backing::Shared(Page::Time),
            GUARD if access == UserAccess::Read => Backing::Guard,
            RESERVED if access == UserAccess::Read => Backing::Reserved,
            _ => return Err(status::BAD_BUFFER),
        };
        Ok(Self {
            extent,
            access,
            backing,
        })
    }
}

// Where `extent`, which begins at page `first` of an object, has the object's page `page`.
fn place(extent: Extent, first: u32, page: u32) -> Option<u64> {
    let into = u64::from(page.checked_sub(first)?);
    (into < extent.pages()).then(|| (extent.first() + into) * PAGE_SIZE)
}

fn write_object(
    object: &MemoryObject,
    out: &mut impl Write,
    placed: impl Fn(u32) -> Option<u64>,
) -> Result<(), u32> {
    for page in 0..object.pages() {
        let start = u64::from(page) * PAGE_SIZE;
        out.page(placed(page), |offset, bytes| {
            object.read(start + offset as u64, bytes)
        })?;
    }
    Ok(())
}

fn read_object(
    context: &mut ThreadContext,
    owner: &World,
    input: &mut impl Read,
    (pages, state): (u32, ObjectState),
    placed: impl Fn(u32) -> Option<u64>,
) -> Result<Local<MemoryObject>, u32> {
    let mut earmark = reserve(context, owner, pages)?;
    let mut object = MemoryObject::new(&mut earmark, Kind::Sealable, pages, 0);
    for page in 0..pages {
        input.page_into_zeroed(placed(page), object.writable_page(page))?;
    }
    let (seal, payer) = if Origin::Object(state).seal() == ObjectState::SealedExec {
        (
            Seal::Execute,
            Some(Payer {
                world: owner.node(),
                quota: &owner.code,
            }),
        )
    } else {
        (Seal::Read, None)
    };
    object
        .seal(context, seal, payer)
        .map_err(|reason| match reason {
            SealRefusal::NoQuota => status::NO_QUOTA,
            SealRefusal::State(_) => status::BUSY,
        })?;
    let object = object.into_backing();
    Ok(owner.memories.insert(&mut earmark, || object))
}
