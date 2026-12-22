use core::sync::atomic::{AtomicBool, Ordering};

use native_abi::Rights;
use native_abi::ring::status;
use world_tree::NodeRef;
use wost::arch::current::extension::{Code, Draft, RIGHTS_WORDS, Refused};
use wost::mm::pool;
use wost::mm::slab::Hold;

use crate::arena::{Local, Pool};
use crate::thread::ThreadContext;
use crate::world::{World, registry};
use crate::{mem, random};

pub(crate) const RIGHTS: Rights = Rights::TRANSFER.union(Rights::WRITE);

type ExtensionPool = Pool<Extension, 8>;

#[derive(Debug)]
pub(crate) struct Extensions {
    pool: ExtensionPool,
    // A draft lies in the kernel's own heap, so a world makes one at a time.
    loading: AtomicBool,
}

impl Extensions {
    pub(crate) const fn new() -> Self {
        Self {
            pool: Pool::new(),
            loading: AtomicBool::new(false),
        }
    }

    pub(crate) fn close(&self) {
        self.pool.close();
    }
}

struct Loading<'world>(&'world AtomicBool);

impl<'world> Loading<'world> {
    fn claim(extensions: &'world Extensions) -> Option<Self> {
        let loading = &extensions.loading;
        (!loading.swap(true, Ordering::AcqRel)).then_some(Self(loading))
    }
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

// Checked code that ring 0 may run, in frames of the world that loaded it.
#[derive(Debug)]
pub(crate) struct Extension {
    code: Code,
    charge: Charge,
}

#[derive(Debug)]
struct Charge {
    quota: NodeRef,
    pages: u32,
}

impl Charge {
    fn take(quota: NodeRef, pages: u32) -> Result<Self, u32> {
        let world = registry::hold(quota).ok_or(status::DEAD)?;
        world.code.debit(pages).map_err(|_| status::NO_QUOTA)?;
        Ok(Self { quota, pages })
    }
}

// A rights policy, the one way to run an extension. The hold drops before the counted reference, so
// an extension that loses its last reference is never borrowed.
#[derive(Debug)]
pub(crate) struct Policy {
    extension: Hold<Extension>,
    reference: Reference,
}

#[derive(Debug)]
struct Reference {
    owner: NodeRef,
    local: Local<Extension>,
}

impl Policy {
    pub(crate) fn new(owner: &World, local: Local<Extension>) -> Result<Self, u32> {
        let pool = &owner.extensions.pool;
        pool.acquire(local).map_err(|_| status::BAD_HANDLE)?;
        let reference = Reference {
            owner: owner.node(),
            local,
        };
        let extension = pool.hold(local).ok_or(status::BAD_HANDLE)?;
        Ok(Self {
            extension,
            reference,
        })
    }

    pub(crate) fn share(&self) -> Result<Self, u32> {
        let owner = registry::hold(self.reference.owner).ok_or(status::DEAD)?;
        Self::new(&owner, self.reference.local)
    }

    // At most 256 instructions that take no lock, so a caller may hold one with interrupts off.
    pub(crate) fn allows(&self, words: &[u64; RIGHTS_WORDS]) -> bool {
        self.extension.code.decide_rights(words)
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn entry(&self) -> u64 {
        self.extension.code.entry()
    }
}

impl Drop for Reference {
    fn drop(&mut self) {
        let Some(owner) = registry::hold(self.owner) else {
            panic!("a world closed before a descendant let go of its policy");
        };
        release(&owner, self.local);
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if let Some(world) = registry::hold(self.quota) {
            world.code.credit(self.pages);
        }
    }
}

const fn refused(refusal: Refused) -> u32 {
    match refusal {
        Refused::Program => status::DENIED,
        Refused::NoMemory => status::NO_MEMORY,
        Refused::NoPlace => status::LIMIT,
    }
}

pub(crate) fn load(
    context: &mut ThreadContext,
    world: &World,
    quota: NodeRef,
    program: &[u8],
) -> Result<Local<Extension>, u32> {
    let _loading = Loading::claim(&world.extensions).ok_or(status::BUSY)?;
    let mut blind = [0; 4];
    random::fill(&mut blind).map_err(|_| status::UNAVAILABLE)?;
    let draft = Draft::rights(program, u32::from_le_bytes(blind)).map_err(refused)?;
    let charge = Charge::take(quota, draft.pages())?;
    let mut earmark = ExtensionPool::frames_for(1)
        .and_then(|frames| frames.checked_add(draft.pages()))
        .and_then(|frames| pool::earmark(context, world.arena(), frames).ok())
        .ok_or(status::NO_MEMORY)?;
    let sealed = draft.seal(context, &mut earmark).map_err(refused)?;
    let code = mem::map_code(context, sealed).map_err(|_| status::NO_MEMORY)?;
    Ok(world
        .extensions
        .pool
        .insert(&mut earmark, || Extension { code, charge }))
}

// The last reference unmaps the code outside the pool's lock, and credits its pages after that.
pub(crate) fn release(world: &World, local: Local<Extension>) {
    match world.extensions.pool.destroy(local) {
        Ok(Some(Extension { code, charge })) => {
            drop(code);
            drop(charge);
        }
        Ok(None) => {}
        Err(reason) => panic!("an extension lost its counted reference: {reason}"),
    }
}
