// What a rights policy reads in the site and object type words of its context.

pub mod site {
    pub const DUPLICATE: u32 = 0;
    // A handle leaves its table in a message or a reply; the sender's world is asked.
    pub const SEND: u32 = 1;
    // A message or a reply brings a handle in; the world it enters is asked.
    pub const RECEIVE: u32 = 2;
    // The right to answer a call that arrived.
    pub const REPLY: u32 = 3;
    // What a spawn takes, and the endpoint it gives the new process; both worlds are asked.
    pub const SPAWN: u32 = 4;
    // A file, directory or stored image found through a directory or an image store.
    pub const OPEN: u32 = 5;
    // The handle a seal gives in place of the one it spends.
    pub const SEAL: u32 = 6;
}

pub mod object {
    pub const ENDPOINT: u32 = 0;
    pub const FILE: u32 = 1;
    pub const DIRECTORY: u32 = 2;
    pub const MEMORY: u32 = 3;
    pub const WORLD: u32 = 4;
    pub const REPLY: u32 = 5;
    pub const SPACE: u32 = 6;
    pub const PROCESS: u32 = 7;
    pub const CODE_QUOTA: u32 = 8;
    pub const CONSOLE: u32 = 9;
    pub const INPUT: u32 = 10;
    pub const IMAGE_STORE: u32 = 11;
    pub const STORED_IMAGE: u32 = 12;
    pub const SNAPSHOT: u32 = 13;
    pub const GUEST: u32 = 14;
    pub const NETWORK_QUEUE: u32 = 15;
    pub const EVENT: u32 = 16;
    pub const EXTENSION: u32 = 17;
    pub const LOG: u32 = 18;
    pub const TRACE: u32 = 19;
}
