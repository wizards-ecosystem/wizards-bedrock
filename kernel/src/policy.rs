use extension_form::rights;
use native_abi::Rights;
use native_abi::policy::site;
use world_tree::NodeRef;
use wost::arch::current::extension::RIGHTS_WORDS;

use crate::channel::Carried;
use crate::object::ObjectRef;
use crate::world::World;

// Where a handle, or a message, gives rise to another handle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum Site {
    Duplicate = site::DUPLICATE,
    Send = site::SEND,
    Receive = site::RECEIVE,
    Reply = site::REPLY,
    Spawn = site::SPAWN,
    Open = site::OPEN,
    Seal = site::SEAL,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Derivation {
    pub(crate) site: Site,
    pub(crate) object: ObjectRef,
    pub(crate) held: Rights,
    pub(crate) asked: Rights,
    // The world whose table or message the object comes from.
    pub(crate) from: NodeRef,
}

// The rights of one new handle. A table takes them in no other form, so whoever adds a handle
// either asks the policy of its world or says here why there is nothing to ask.
#[derive(Debug)]
pub(crate) struct Allowed(Rights);

impl Allowed {
    // For an object made for the caller, which came from no handle and no message.
    pub(crate) const fn minted(rights: Rights) -> Self {
        Self(rights)
    }

    // The world this arrives in was asked before the handle entered an inbox or a reply of it.
    pub(crate) const fn admitted(carried: &Carried) -> Self {
        Self(carried.rights)
    }

    pub(crate) const fn rights(&self) -> Rights {
        self.0
    }
}

// `None` when the policy of `world` refuses.
pub(crate) fn derive(world: &World, asked: Derivation) -> Option<Allowed> {
    if let Some(policy) = world.policy()
        && !policy.allows(&words(world.node(), &asked))
    {
        return None;
    }
    Some(Allowed(asked.asked))
}

fn words(here: NodeRef, asked: &Derivation) -> [u64; RIGHTS_WORDS] {
    let foreign = asked.object.is_foreign(asked.from, here);
    let mut words = [0; RIGHTS_WORDS];
    for (word, value) in [
        (rights::SITE, asked.site as u32),
        (rights::OBJECT_TYPE, asked.object.kind() as u32),
        (rights::HELD, asked.held.bits()),
        (rights::ASKED, asked.asked.bits()),
        (rights::FOREIGN, u32::from(foreign)),
    ] {
        words[word as usize] = u64::from(value);
    }
    words
}
