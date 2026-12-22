use core::net::SocketAddrV4;
use std::collections::HashMap;

use net_core::sequence::SequenceNumber;
use net_core::wire::tcp::{self, Flags};

// Puts the bytes of each direction of the connections between machines in order.
#[derive(Default)]
pub(super) struct Flows(HashMap<(SocketAddrV4, SocketAddrV4), Flow>);

struct Flow {
    next: SequenceNumber,
    early: Vec<(SequenceNumber, Vec<u8>)>,
    bytes: Vec<u8>,
}

impl Flows {
    // The bytes that are in order and not yet consumed. The caller leaves those it cannot use yet.
    pub(super) fn take(
        &mut self,
        way: (SocketAddrV4, SocketAddrV4),
        header: &tcp::Header,
        text: &[u8],
    ) -> Option<&mut Vec<u8>> {
        let sequence = SequenceNumber(header.sequence);
        if header.flags.contains(Flags::SYN) {
            self.0.insert(
                way,
                Flow {
                    next: sequence.advance(1),
                    early: Vec::new(),
                    bytes: Vec::new(),
                },
            );
            return None;
        }
        let flow = self.0.get_mut(&way)?;
        if !text.is_empty() {
            flow.early.push((sequence, text.to_vec()));
        }
        while let Some(index) = flow
            .early
            .iter()
            .position(|(sequence, _)| sequence.is_at_or_before(flow.next))
        {
            let (sequence, text) = flow.early.swap_remove(index);
            let known = flow.next.count_since(sequence);
            if let Some(new) = text.get(known as usize..) {
                flow.bytes.extend(new);
                flow.next = flow.next.advance(new.len() as u32);
            }
        }
        Some(&mut flow.bytes)
    }
}
