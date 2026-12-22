use native_abi::ring::status;
use native_abi::witness::network::is_witness_frame;
use net_core::wire::arp::{self, Operation, Packet};
use net_core::wire::ethernet::{self, EtherType, Header};
use witness_rt::{Data, Entry};

use crate::boot_program::{Failure, Session};
use crate::network_link::{self, FRAME, MESSAGE_BYTES, StackSide};
use crate::network_setup::{self, Tenant};

// Stands where the stack does: answers ARP for each tenant and returns its witness frames.
pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (tenants, link) = network_setup::receive(&mut session, &mut data, channel)?;
    let StackSide {
        driver,
        mut outgoing,
        mut incoming,
    } = StackSide::open(&mut session, &mut data, link, tenants)?;
    let mut frame = [0; MESSAGE_BYTES];
    let mut seen = 0;
    loop {
        let mut busy = false;
        let mut asleep = false;
        for (tenant, ring) in incoming.iter_mut().flatten() {
            while outgoing.has_room().map_err(network_link::broken)?
                && let Some(message) = ring.pop(&mut frame).map_err(network_link::broken)?
            {
                busy = true;
                if message.kind != FRAME {
                    return Err(Failure::Child);
                }
                if let Some(length) = answer(tenant, &mut frame, message.length) {
                    outgoing
                        .push(FRAME, &frame[..length])
                        .map_err(network_link::broken)?;
                }
            }
            asleep |= ring.release();
        }
        asleep |= outgoing.publish();
        if asleep {
            match network_link::raise(driver) {
                // The driver's end takes nothing here with it.
                Ok(()) | Err(Failure::Refused(_, status::DEAD)) => {}
                Err(failure) => return Err(failure),
            }
        }
        if busy {
            continue;
        }
        let mut idle = true;
        if outgoing.has_room().map_err(network_link::broken)? {
            for (_, ring) in incoming.iter_mut().flatten() {
                idle &= ring.prepare_sleep().map_err(network_link::broken)?;
            }
        } else {
            idle = outgoing.prepare_sleep().map_err(network_link::broken)?;
        }
        if idle {
            seen = crate::event::wait(seen, u64::MAX);
            if seen.cast_signed() <= 0 {
                return Err(Failure::Child);
            }
        }
        outgoing.end_sleep();
        for (_, ring) in incoming.iter_mut().flatten() {
            ring.end_sleep();
        }
    }
}

// Turns a frame into its reply in place and answers the reply's length.
fn answer(tenant: &Tenant, frame: &mut [u8; MESSAGE_BYTES], length: usize) -> Option<usize> {
    let received = frame.get(..length)?;
    if is_witness_frame(received) {
        if !received.starts_with(&tenant.hardware.0) {
            return None;
        }
        frame.copy_within(6..12, 0);
        frame[6..12].copy_from_slice(&tenant.hardware.0);
        return Some(length);
    }
    let (header, payload) = ethernet::parse(received).ok()?;
    if header.ether_type != EtherType::Arp {
        return None;
    }
    let request = arp::parse(payload).ok()?;
    if request.operation != Operation::Request || request.target_protocol != tenant.address {
        return None;
    }
    let reply = Header {
        destination: request.sender_hardware,
        source: tenant.hardware,
        ether_type: EtherType::Arp,
    };
    let body = Packet {
        operation: Operation::Reply,
        sender_hardware: tenant.hardware,
        sender_protocol: tenant.address,
        target_hardware: request.sender_hardware,
        target_protocol: request.sender_protocol,
    };
    let start = ethernet::emit(reply, frame).ok()?;
    let end = arp::emit(body, &mut frame[start..]).ok()?;
    Some(start + end)
}
