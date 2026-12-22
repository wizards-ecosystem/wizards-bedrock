use native_abi::Rights;
use net_core::wire::ethernet::MacAddress;
use net_core::wire::ipv4::Ipv4Address;
use witness_rt::Data;

use crate::boot_program::{Failure, Session};
use crate::packet::{read_packet, send_packet};

// The supervisor's one message to the driver and to the stack: the version, the tenant count and a
// row for each tenant, with one end of the channel that joins the two.
const VERSION: u32 = 1;
const COUNT_AT: usize = 4;
const ROWS_AT: usize = 8;
const ROW_BYTES: usize = 12;
const ADDRESS_AT: usize = 8;
const BYTES: usize = ROWS_AT + TENANTS * ROW_BYTES;
const ENDPOINT: Rights = Rights::TRANSFER.union(Rights::READ).union(Rights::WRITE);

pub(super) const TENANTS: usize = 8;

#[derive(Clone, Copy)]
pub(super) struct Tenant {
    pub(super) hardware: MacAddress,
    pub(super) address: Ipv4Address,
}

pub(super) fn send(
    session: &mut Session,
    data: &mut Data,
    to: u64,
    tenants: &[Tenant],
    link: u64,
) -> Result<(), Failure> {
    let mut bytes = [0; BYTES];
    bytes[..COUNT_AT].copy_from_slice(&VERSION.to_le_bytes());
    bytes[COUNT_AT..ROWS_AT].copy_from_slice(&(tenants.len() as u32).to_le_bytes());
    for (index, tenant) in tenants.iter().enumerate() {
        let row = bytes
            .get_mut(ROWS_AT + index * ROW_BYTES..)
            .and_then(|rows| rows.first_chunk_mut::<ROW_BYTES>())
            .ok_or(Failure::Child)?;
        row[..6].copy_from_slice(&tenant.hardware.0);
        row[ADDRESS_AT..].copy_from_slice(&tenant.address.octets());
    }
    send_packet(session, data, to, &bytes, &[(link, ENDPOINT)])
}

// The tenants, each at its index in the table, and the end of the link.
pub(super) fn receive(
    session: &mut Session,
    data: &mut Data,
    from: u64,
) -> Result<([Option<Tenant>; TENANTS], u64), Failure> {
    let (bytes, [link]) = read_packet::<BYTES, 1>(session, data, from)?;
    let word =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let count = word(COUNT_AT) as usize;
    if word(0) != VERSION || !(1..=TENANTS).contains(&count) {
        return Err(Failure::Child);
    }
    let mut tenants = [None; TENANTS];
    let rows = bytes[ROWS_AT..].as_chunks::<ROW_BYTES>().0;
    for (tenant, row) in tenants.iter_mut().zip(rows).take(count) {
        let [a, b, c, d, e, f, _, _, address @ ..] = *row;
        *tenant = Some(Tenant {
            hardware: MacAddress([a, b, c, d, e, f]),
            address: Ipv4Address::from_octets(address),
        });
    }
    Ok((tenants, link))
}
