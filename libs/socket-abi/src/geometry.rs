use packet_ring::Layout;

// How many connections one session has open at once.
pub const AREAS: usize = 16;

// A program has at most one request waiting beside a close of each connection.
const CONTROL_SLOTS: u32 = 32;
const _: () = assert!(
    CONTROL_SLOTS as usize > AREAS,
    "a request or event ring is too small for its senders"
);
const CONTROL: Layout = Layout::new(CONTROL_SLOTS, 64);
const STREAM: Layout = Layout::new(8, 2048);
const AREA_BYTES: usize = 2 * STREAM.bytes();
const AREAS_AT: usize = 2 * CONTROL.bytes();

pub const MESSAGE_BYTES: usize = CONTROL.message_bytes();
// The most stream bytes one message carries.
pub const TEXT_BYTES: usize = STREAM.message_bytes();
pub const SESSION_BYTES: usize = AREAS_AT + AREAS * AREA_BYTES;

// One ring of the session object: where it starts and its shape.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Part {
    pub at: usize,
    pub layout: Layout,
}

// From the program to the stack.
pub const REQUESTS: Part = Part {
    at: 0,
    layout: CONTROL,
};
// From the stack to the program.
pub const EVENTS: Part = Part {
    at: CONTROL.bytes(),
    layout: CONTROL,
};

// The place of one connection in a session: a ring each way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Area(u8);

impl Area {
    pub const ALL: [Self; AREAS] = {
        let mut all = [Self(0); AREAS];
        let mut index = 0;
        while index < AREAS {
            all[index] = Self(index as u8);
            index += 1;
        }
        all
    };

    pub(crate) fn new(index: usize) -> Option<Self> {
        (index < AREAS).then_some(Self(index as u8))
    }

    pub const fn index(self) -> usize {
        self.0 as usize
    }

    // From the program to the stack.
    pub const fn outbound(self) -> Part {
        Part {
            at: AREAS_AT + self.index() * AREA_BYTES,
            layout: STREAM,
        }
    }

    // From the stack to the program.
    pub const fn inbound(self) -> Part {
        Part {
            at: self.outbound().at + STREAM.bytes(),
            layout: STREAM,
        }
    }
}
