use core::sync::atomic::Ordering;

use handle_space::{Entry as Generation, Mixer, Quota, SLOTS, Slot};
use memory_object::ObjectState;
use native_abi::Rights;
use native_abi::ring::status;
use wost::mm::pool::{self, Earmark};
use wost::mm::slab::Blank;

use super::{Table, TableRef, entry_mut};
use crate::arena::Pages;
use crate::memory::Kind;
use crate::object::ObjectRef;
use crate::space::Space;
use crate::thread::ThreadContext;
use crate::world::World;
use crate::world::archive::{Read, Write};

const SLOTS_PER_BLOCK: u32 = 128;

#[derive(Clone, Copy, Debug)]
enum Saved {
    Free(u64),
    Memory {
        generation: u64,
        record: u8,
        rights: Rights,
    },
    Retired,
}

#[derive(Debug)]
struct Block([Saved; SLOTS_PER_BLOCK as usize]);

impl Blank for Block {
    const BLANK: Self = Self([Saved::Free(0); SLOTS_PER_BLOCK as usize]);
}

#[derive(Debug)]
pub(crate) struct TableImage {
    mixer: Mixer,
    capacity: u32,
    blocks: Pages<Block>,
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

    pub(crate) fn capture(
        context: &mut ThreadContext,
        owner: &World,
        from: &World,
        table: &Table,
        space: &mut Space,
    ) -> Result<Self, u32> {
        let mut image = Self::build(context, owner, table.mixer, table.capacity)?;
        let mut entries = table.entries.lock(context);
        let counts = table.counts.load(Ordering::Acquire);
        if Quota::reserved(counts) != 0 {
            return Err(status::BUSY);
        }
        let mut charged = 0;
        for index in 0..table.capacity {
            let entry = entry_mut(&mut entries, index).ok_or(status::DEAD)?;
            *image.slot(index)? = match (entry.generation, entry.held) {
                (Generation::Free(generation), None) => Saved::Free(generation),
                (Generation::Retired, None) => {
                    charged += 1;
                    Saved::Retired
                }
                (Generation::Live(generation), Some((ObjectRef::Memory(local), rights))) => {
                    let object = from.memories.hold(local).ok_or(status::DEAD)?;
                    if object.kind() != Kind::Sealable
                        || object.state() != ObjectState::Writable
                        || !Kind::Sealable.rights().contains(rights)
                    {
                        return Err(status::DENIED);
                    }
                    let record = space.memory_record(local).ok_or(status::DENIED)?;
                    charged += 1;
                    Saved::Memory {
                        generation,
                        record,
                        rights,
                    }
                }
                (Generation::Moving(_), _) => return Err(status::BUSY),
                _ => return Err(status::DENIED),
            };
        }
        if charged != Quota::live(counts) {
            return Err(status::BUSY);
        }
        Ok(image)
    }

    pub(crate) fn save(&self, out: &mut impl Write) -> Result<(), u32> {
        out.u64(self.mixer.bits())?;
        out.u32(self.capacity)?;
        for index in 0..self.capacity {
            match self.get(index)? {
                Saved::Free(generation) => {
                    out.u8(0)?;
                    out.u64(generation)?;
                }
                Saved::Memory {
                    generation,
                    record,
                    rights,
                } => {
                    out.u8(1)?;
                    out.u64(generation)?;
                    out.u8(record)?;
                    out.u32(rights.bits())?;
                }
                Saved::Retired => out.u8(2)?,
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
        for index in 0..capacity {
            *image.slot(index)? = match input.u8()? {
                tag @ (0 | 1) => {
                    let generation = input.u64()?;
                    Slot::new(index, generation).ok_or(status::BAD_BUFFER)?;
                    if tag == 0 {
                        Saved::Free(generation)
                    } else {
                        let record = input.u8()?;
                        let rights = Rights::from_bits(input.u32()?).ok_or(status::BAD_BUFFER)?;
                        if !Kind::Sealable.rights().contains(rights) {
                            return Err(status::BAD_BUFFER);
                        }
                        Saved::Memory {
                            generation,
                            record,
                            rights,
                        }
                    }
                }
                2 => Saved::Retired,
                _ => return Err(status::BAD_BUFFER),
            };
        }
        Ok(image)
    }

    pub(crate) fn rekey(&self, mixer: Mixer) -> u64 {
        self.mixer.rekey(mixer)
    }

    pub(crate) fn restore(
        &self,
        earmark: &mut Earmark,
        world: &World,
        space: &mut Space,
        mixer: Mixer,
    ) -> Result<TableRef, u32> {
        if self.capacity != world.handles() {
            return Err(status::BAD_BUFFER);
        }
        let mut table = Table::new(earmark, mixer, self.capacity);
        if let Err(reason) = self.populate(&mut table, world, space) {
            table.drain(world);
            return Err(reason);
        }
        Ok(TableRef {
            world: world.node(),
            table: world.tables.insert(earmark, || table),
        })
    }

    fn populate(&self, table: &mut Table, world: &World, space: &mut Space) -> Result<(), u32> {
        let mut seen = 0u64;
        let mut counts = Quota::EMPTY;
        let entries = table.entries.get_mut();
        for index in 0..self.capacity {
            let entry = entry_mut(entries, index).ok_or(status::DEAD)?;
            entry.generation = match self.get(index)? {
                Saved::Free(generation) => {
                    entry.generation = Generation::Free(generation);
                    continue;
                }
                Saved::Retired => Generation::Retired,
                Saved::Memory {
                    generation,
                    record,
                    rights,
                } => {
                    let bit = 1u64
                        .checked_shl(u32::from(record))
                        .ok_or(status::BAD_BUFFER)?;
                    if seen & bit != 0 {
                        return Err(status::BAD_BUFFER);
                    }
                    seen |= bit;
                    let local = space.record_memory(record).ok_or(status::BAD_BUFFER)?;
                    let memory = world.memories.hold(local).ok_or(status::DEAD)?;
                    if memory.kind() != Kind::Sealable || memory.state() != ObjectState::Writable {
                        return Err(status::DENIED);
                    }
                    world.memories.acquire(local).map_err(|_| status::LIMIT)?;
                    entry.held = Some((ObjectRef::Memory(local), rights));
                    Generation::Live(generation)
                }
            };
            counts = Quota::take(counts, self.capacity as usize).ok_or(status::LIMIT)?;
        }
        *table.counts.get_mut() = counts;
        Ok(())
    }
}
