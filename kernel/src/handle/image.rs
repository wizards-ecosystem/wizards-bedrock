use core::sync::atomic::Ordering;

use handle_space::snapshot::{Allowed, Binding, Reference, Restoration, Saved};
use handle_space::{Entry as Generation, Mixer, Quota, SLOTS};
use memory_object::ObjectState;
use native_abi::Rights;
use native_abi::ring::status;
use wost::arch::current::vmx::GuestImage;
use wost::mm::pool::{self, Earmark};
use wost::mm::slab::Blank;

use super::{Table, TableRef, entry_mut};
use crate::arena::{Local, Pages};
use crate::memory::{Kind, MemoryObject, SEALED_RIGHTS};
use crate::object::{ObjectRef, ObjectType};
use crate::space::{HELD, Image, Space};
use crate::thread::ThreadContext;
use crate::world::World;
use crate::world::archive::{Read, Write};
use crate::{channel, guest};

const SLOTS_PER_BLOCK: u32 = 128;
const ALLOWED: Allowed = Allowed {
    writable: Kind::Sealable.rights().bits(),
    sealed: SEALED_RIGHTS.bits(),
    guest: guest::RIGHTS.bits(),
    endpoint: channel::RIGHTS.bits(),
};
const EMPTY: Saved = Saved {
    tag: 0,
    generation: 0,
    held: None,
};

const WRITABLE: u8 = 1;
const SEALED: u8 = 2;
const ENDPOINT: u8 = 3;

#[derive(Debug)]
struct Block([Saved; SLOTS_PER_BLOCK as usize]);

impl Blank for Block {
    const BLANK: Self = Self([EMPTY; SLOTS_PER_BLOCK as usize]);
}

#[derive(Debug)]
pub(crate) struct TableImage {
    mixer: Mixer,
    capacity: u32,
    blocks: Pages<Block>,
    guest: Option<GuestImage>,
}

impl TableImage {
    fn build(
        context: &mut ThreadContext,
        owner: &World,
        mixer: Mixer,
        capacity: u32,
    ) -> Result<Self, u32> {
        let count = capacity.div_ceil(SLOTS_PER_BLOCK);
        let mut earmark = pool::earmark(context, owner.arena(), Pages::<Block>::frames_for(count))
            .map_err(|_| status::NO_MEMORY)?;
        Ok(Self {
            mixer,
            capacity,
            blocks: Pages::build(&mut earmark, count),
            guest: None,
        })
    }

    fn slot(&mut self, index: u32) -> Result<&mut Saved, u32> {
        let block = self
            .blocks
            .get_mut(index / SLOTS_PER_BLOCK)
            .ok_or(status::BAD_BUFFER)?;
        Ok(&mut block.0[(index % SLOTS_PER_BLOCK) as usize])
    }

    fn get(&self, index: u32) -> Result<Saved, u32> {
        let block = self
            .blocks
            .get(index / SLOTS_PER_BLOCK)
            .ok_or(status::BAD_BUFFER)?;
        Ok(block.0[(index % SLOTS_PER_BLOCK) as usize])
    }

    pub(crate) const fn has_guest(&self) -> bool {
        self.guest.is_some()
    }

    // The slot a clone fills with an endpoint, and the rights it kept.
    pub(crate) fn reconnect_slot(&self) -> Option<(u32, Rights)> {
        (0..self.capacity).find_map(|index| match self.get(index).ok()?.held {
            Some((Reference::Endpoint, rights)) => Some((index, Rights::from_bits(rights)?)),
            _ => None,
        })
    }

    pub(crate) fn capture(
        context: &mut ThreadContext,
        owner: &World,
        from: &World,
        table: &Table,
        (space, saved): (&mut Space, &mut Image),
    ) -> Result<Self, u32> {
        let mut image = Self::build(context, owner, table.mixer, table.capacity)?;
        let counts = table.counts.load(Ordering::Acquire);
        if Quota::reserved(counts) != 0 {
            return Err(status::BUSY);
        }
        let mut check = Restoration::new(table.capacity, ALLOWED);
        for index in 0..table.capacity {
            // The world is frozen, so an entry stays what this copy of it says.
            let (generation, held) = {
                let mut entries = table.entries.lock(context);
                let entry = entry_mut(&mut entries, index).ok_or(status::DEAD)?;
                (entry.generation, entry.held)
            };
            if let Generation::Moving(_) = generation {
                return Err(status::BUSY);
            }
            let held = match held {
                None => None,
                Some((object, rights)) => {
                    let reference = match object {
                        ObjectRef::Memory(local) => {
                            let object = from.memories.hold(local).ok_or(status::DEAD)?;
                            match (object.kind(), object.state()) {
                                (Kind::Sealable, ObjectState::Writable) => Reference::Writable(
                                    space.memory_record(local).ok_or(status::DENIED)?,
                                ),
                                (Kind::Sealable, ObjectState::SealedRead) => Reference::Sealed(
                                    saved.hold_sealed(context, owner, from, space, local)?,
                                ),
                                _ => return Err(status::DENIED),
                            }
                        }
                        ObjectRef::Guest(local) => {
                            image.guest = Some(guest::freeze(context, owner, from, local)?);
                            Reference::Guest
                        }
                        ObjectRef::Endpoint(_) | ObjectRef::Dead(ObjectType::Endpoint) => {
                            Reference::Endpoint
                        }
                        _ => return Err(status::DENIED),
                    };
                    Some((reference, rights.bits()))
                }
            };
            let binding = Binding {
                entry: generation,
                held,
            };
            *image.slot(index)? = check.capture(index, binding).ok_or(status::DENIED)?;
        }
        if check.finish() != Some(counts) {
            return Err(status::BUSY);
        }
        Ok(image)
    }

    pub(crate) fn save(&self, out: &mut impl Write) -> Result<(), u32> {
        out.u64(self.mixer.bits())?;
        out.u32(self.capacity)?;
        for index in 0..self.capacity {
            let saved = self.get(index)?;
            out.u8(saved.tag)?;
            if saved.tag <= 1 {
                out.u64(saved.generation)?;
            }
            if let Some((reference, rights)) = saved.held {
                match reference {
                    Reference::Writable(record) => {
                        out.u8(WRITABLE)?;
                        out.u8(record)?;
                    }
                    Reference::Sealed(index) => {
                        out.u8(SEALED)?;
                        out.u8(index)?;
                    }
                    Reference::Endpoint => out.u8(ENDPOINT)?,
                    Reference::Guest => return Err(status::DENIED),
                }
                out.u32(rights)?;
            }
        }
        Ok(())
    }

    pub(crate) fn load(
        context: &mut ThreadContext,
        owner: &World,
        input: &mut impl Read,
        capacity: u32,
    ) -> Result<Self, u32> {
        let bits = input.u64()?;
        let mixer = Mixer::from_derived(bits.to_le_bytes());
        if mixer.bits() != bits || capacity > SLOTS || input.u32()? != capacity {
            return Err(status::BAD_BUFFER);
        }
        let mut image = Self::build(context, owner, mixer, capacity)?;
        let mut check = Restoration::new(capacity, ALLOWED);
        for index in 0..capacity {
            let tag = input.u8()?;
            let generation = if tag <= 1 { input.u64()? } else { 0 };
            let held = if tag == 1 {
                let reference = match input.u8()? {
                    WRITABLE => Reference::Writable(input.u8()?),
                    SEALED => Reference::Sealed(input.u8()?),
                    ENDPOINT => Reference::Endpoint,
                    _ => return Err(status::BAD_BUFFER),
                };
                Some((reference, input.u32()?))
            } else {
                None
            };
            let saved = Saved {
                tag,
                generation,
                held,
            };
            check.install(index, saved).ok_or(status::BAD_BUFFER)?;
            *image.slot(index)? = saved;
        }
        Ok(image)
    }

    pub(crate) fn rekey(&self, mixer: Mixer) -> u64 {
        self.mixer.rekey(mixer)
    }

    pub(crate) fn restore(
        &self,
        context: &mut ThreadContext,
        earmark: &mut Earmark,
        (owner, world): (&World, &World),
        (space, saved): (&mut Space, &Image),
        mixer: Mixer,
    ) -> Result<TableRef, u32> {
        if self.capacity != world.handles() {
            return Err(status::BAD_BUFFER);
        }
        let mut table = Table::new(earmark, mixer, self.capacity);
        if let Err(reason) = self.populate(context, &mut table, (owner, world), (space, saved)) {
            table.drain(world);
            return Err(reason);
        }
        Ok(TableRef::insert(earmark, world.node(), world, table))
    }

    fn populate(
        &self,
        context: &mut ThreadContext,
        table: &mut Table,
        (owner, world): (&World, &World),
        (space, saved): (&mut Space, &Image),
    ) -> Result<(), u32> {
        let mut restoration = Restoration::new(self.capacity, ALLOWED);
        let mut sealed: [Option<Local<MemoryObject>>; HELD] = [None; HELD];
        let entries = table.entries.get_mut();
        for index in 0..self.capacity {
            let entry = entry_mut(entries, index).ok_or(status::DEAD)?;
            let restored = restoration
                .install(index, self.get(index)?)
                .ok_or(status::BAD_BUFFER)?;
            if let Some((reference, rights)) = restored.held {
                let rights = Rights::from_bits(rights).ok_or(status::BAD_BUFFER)?;
                let object = match reference {
                    Reference::Writable(record) => {
                        let local = space.record_memory(record).ok_or(status::BAD_BUFFER)?;
                        let memory = world.memories.hold(local).ok_or(status::DEAD)?;
                        if memory.kind() != Kind::Sealable
                            || memory.state() != ObjectState::Writable
                        {
                            return Err(status::DENIED);
                        }
                        world.memories.acquire(local).map_err(|_| status::LIMIT)?;
                        ObjectRef::Memory(local)
                    }
                    Reference::Sealed(index) => {
                        let seat = sealed
                            .get_mut(usize::from(index))
                            .ok_or(status::BAD_BUFFER)?;
                        let local = match *seat {
                            Some(local) => {
                                world.memories.acquire(local).map_err(|_| status::LIMIT)?;
                                local
                            }
                            None => {
                                *seat.insert(saved.restore_sealed(context, owner, world, index)?)
                            }
                        };
                        ObjectRef::Memory(local)
                    }
                    Reference::Guest => {
                        let image = self.guest.as_ref().ok_or(status::BAD_BUFFER)?;
                        ObjectRef::Guest(guest::restore(context, world, image)?)
                    }
                    Reference::Endpoint => ObjectRef::Dead(ObjectType::Endpoint),
                };
                entry.held = Some((object, rights));
            }
            entry.generation = restored.entry;
        }
        *table.counts.get_mut() = restoration.finish().ok_or(status::BAD_BUFFER)?;
        Ok(())
    }
}
