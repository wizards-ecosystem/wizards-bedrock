use core::sync::atomic::Ordering;

use handle_space::snapshot::{Binding, Restoration, Saved};
use handle_space::{Entry as Generation, Mixer, Quota, SLOTS};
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
const ALLOWED: u32 = Kind::Sealable.rights().bits();
const EMPTY: Saved = Saved {
    tag: 0,
    generation: 0,
    memory: None,
};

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
        let mut check = Restoration::new(table.capacity, ALLOWED);
        for index in 0..table.capacity {
            let entry = entry_mut(&mut entries, index).ok_or(status::DEAD)?;
            let memory = match (entry.generation, entry.held) {
                (Generation::Moving(_), _) => return Err(status::BUSY),
                (_, None) => None,
                (_, Some((ObjectRef::Memory(local), rights))) => {
                    let object = from.memories.hold(local).ok_or(status::DEAD)?;
                    if object.kind() != Kind::Sealable || object.state() != ObjectState::Writable {
                        return Err(status::DENIED);
                    }
                    let record = space.memory_record(local).ok_or(status::DENIED)?;
                    Some((record, rights.bits()))
                }
                _ => return Err(status::DENIED),
            };
            let binding = Binding {
                entry: entry.generation,
                memory,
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
            if let Some((record, rights)) = saved.memory {
                out.u8(record)?;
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
            let saved = Saved {
                tag,
                generation: if tag <= 1 { input.u64()? } else { 0 },
                memory: if tag == 1 {
                    Some((input.u8()?, input.u32()?))
                } else {
                    None
                },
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
        let mut restoration = Restoration::new(self.capacity, ALLOWED);
        let entries = table.entries.get_mut();
        for index in 0..self.capacity {
            let entry = entry_mut(entries, index).ok_or(status::DEAD)?;
            let restored = restoration
                .install(index, self.get(index)?)
                .ok_or(status::BAD_BUFFER)?;
            if let Some((record, rights)) = restored.memory {
                let rights = Rights::from_bits(rights).ok_or(status::BAD_BUFFER)?;
                let local = space.record_memory(record).ok_or(status::BAD_BUFFER)?;
                let memory = world.memories.hold(local).ok_or(status::DEAD)?;
                if memory.kind() != Kind::Sealable || memory.state() != ObjectState::Writable {
                    return Err(status::DENIED);
                }
                world.memories.acquire(local).map_err(|_| status::LIMIT)?;
                entry.held = Some((ObjectRef::Memory(local), rights));
            }
            entry.generation = restored.entry;
        }
        *table.counts.get_mut() = restoration.finish().ok_or(status::BAD_BUFFER)?;
        Ok(())
    }
}
