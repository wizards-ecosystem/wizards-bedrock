use native_abi::Rights;
use net_core::stack::Interface;
use net_core::wire::ethernet::MacAddress;
use net_core::wire::ipv4::Ipv4Address;
use witness_rt::Data;

use crate::boot_program::{Failure, Session};
use crate::packet::{read_packet, send_packet};

// The supervisor's one message to the driver and to the stack: the version, the tenant count and a
// row for each tenant, with one end of the channel that joins the two.
const VERSION: u32 = 2;
const COUNT_AT: usize = 4;
const ROWS_AT: usize = 8;
const ROW_BYTES: usize = 16;
const BYTES: usize = ROWS_AT + TENANTS * ROW_BYTES;
pub(super) const ENDPOINT: Rights = Rights::TRANSFER.union(Rights::READ).union(Rights::WRITE);

pub(super) const TENANTS: usize = 8;

pub(super) fn send(
    session: &mut Session,
    data: &mut Data,
    to: u64,
    tenants: &[Interface],
    link: u64,
) -> Result<(), Failure> {
    let mut bytes = [0; BYTES];
    bytes[..COUNT_AT].copy_from_slice(&VERSION.to_le_bytes());
    bytes[COUNT_AT..ROWS_AT].copy_from_slice(&(tenants.len() as u32).to_le_bytes());
    let rows = bytes[ROWS_AT..].as_chunks_mut::<ROW_BYTES>().0;
    for (row, tenant) in rows.iter_mut().zip(tenants) {
        let gateway = tenant.gateway.unwrap_or(Ipv4Address::UNSPECIFIED);
        row[..6].copy_from_slice(&tenant.hardware.0);
        row[6] = tenant.prefix_length;
        row[8..12].copy_from_slice(&tenant.address.octets());
        row[12..].copy_from_slice(&gateway.octets());
    }
    send_packet(session, data, to, &bytes, &[(link, ENDPOINT)])
}

// The tenants, each at its index in the table, and the end of the link.
pub(super) fn receive(
    session: &mut Session,
    data: &mut Data,
    from: u64,
) -> Result<([Option<Interface>; TENANTS], u64), Failure> {
    let (bytes, [link]) = read_packet::<BYTES, 1>(session, data, from)?;
    let count = word(&bytes, COUNT_AT) as usize;
    if word(&bytes, 0) != VERSION || !(1..=TENANTS).contains(&count) {
        return Err(Failure::Child);
    }
    let mut tenants = [None; TENANTS];
    let rows = bytes[ROWS_AT..].as_chunks::<ROW_BYTES>().0;
    for (tenant, row) in tenants.iter_mut().zip(rows).take(count) {
        let [a, b, c, d, e, f, prefix_length, _, h, i, j, k, gateway @ ..] = *row;
        let gateway = Ipv4Address::from_octets(gateway);
        *tenant = Some(Interface {
            hardware: MacAddress([a, b, c, d, e, f]),
            address: Ipv4Address::from_octets([h, i, j, k]),
            prefix_length,
            gateway: (!gateway.is_unspecified()).then_some(gateway),
        });
    }
    Ok((tenants, link))
}

// One of the sessions of one tenant.
#[derive(Clone, Copy)]
pub(super) struct Place {
    pub(super) tenant: usize,
    pub(super) session: usize,
}

// What the supervisor asks of the running stack, over the channel the setup came through.
#[derive(Clone, Copy)]
pub(super) enum Order {
    // Comes with the end of the channel whose other end the program has.
    Open(Place),
    // The program is gone. The stack answers with its counts.
    End(Place),
    // Every program of the tenant is gone, and no other comes.
    Retire(usize),
}

pub(super) const ORDER_BYTES: usize = 12;
const OPEN: u32 = 1;
const END: u32 = 2;
const RETIRE: u32 = 3;

impl Order {
    pub(super) fn encode(self) -> [u8; ORDER_BYTES] {
        let (kind, place) = match self {
            Self::Open(place) => (OPEN, place),
            Self::End(place) => (END, place),
            Self::Retire(tenant) => (RETIRE, Place { tenant, session: 0 }),
        };
        let mut bytes = [0; ORDER_BYTES];
        bytes[..4].copy_from_slice(&kind.to_le_bytes());
        bytes[4..8].copy_from_slice(&(place.tenant as u32).to_le_bytes());
        bytes[8..].copy_from_slice(&(place.session as u32).to_le_bytes());
        bytes
    }

    pub(super) fn decode(bytes: &[u8; ORDER_BYTES]) -> Option<Self> {
        let place = Place {
            tenant: word(bytes, 4) as usize,
            session: word(bytes, 8) as usize,
        };
        match word(bytes, 0) {
            OPEN => Some(Self::Open(place)),
            END => Some(Self::End(place)),
            RETIRE => Some(Self::Retire(place.tenant)),
            _ => None,
        }
    }
}

// The messages and bytes of one kind of copy.
#[derive(Clone, Copy, Default)]
pub(super) struct Tally {
    pub(super) messages: u64,
    pub(super) bytes: u64,
}

impl Tally {
    pub(super) const fn add(&mut self, bytes: usize) {
        self.messages += 1;
        self.bytes += bytes as u64;
    }
}

// Every copy the stack makes between shared memory and its own, and the frames that reached a tenant
// but bore another's hardware address. `Stack::counters` has the rest.
#[derive(Clone, Copy, Default)]
pub(super) struct Copies {
    pub(super) frames_in: Tally,
    pub(super) frames_out: Tally,
    pub(super) from_programs: Tally,
    pub(super) to_programs: Tally,
    pub(super) strays: u64,
}

pub(super) const COPIES_BYTES: usize = 72;

impl Copies {
    pub(super) fn encode(&self) -> [u8; COPIES_BYTES] {
        let tallies = [
            self.frames_in,
            self.frames_out,
            self.from_programs,
            self.to_programs,
        ];
        let words = tallies
            .iter()
            .flat_map(|tally| [tally.messages, tally.bytes])
            .chain([self.strays]);
        let mut bytes = [0; COPIES_BYTES];
        for (out, word) in bytes.as_chunks_mut().0.iter_mut().zip(words) {
            *out = word.to_le_bytes();
        }
        bytes
    }

    pub(super) fn decode(bytes: &[u8; COPIES_BYTES]) -> Self {
        let words = bytes.as_chunks::<8>().0;
        let tally = |index: usize| Tally {
            messages: u64::from_le_bytes(words[2 * index]),
            bytes: u64::from_le_bytes(words[2 * index + 1]),
        };
        Self {
            frames_in: tally(0),
            frames_out: tally(1),
            from_programs: tally(2),
            to_programs: tally(3),
            strays: u64::from_le_bytes(words[8]),
        }
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}
