use core::convert::Infallible;

use native_abi::Call;
use native_abi::ring::{Completion, Opcode, Submission, status};
use net_core::wire::ethernet::MacAddress;
use witness_rt::{Entry, Ring};

use crate::boot_program::{Failure, Session};
use crate::network_filter::Filters;
use crate::network_link::{self, DriverSide, FRAME, MESSAGE_BYTES};
use crate::nic::{self, Awaited, E1000e, Lent, Nic, Virtio};
use crate::{E1000E_DRIVER, VIRTIO_DRIVER, network_setup};

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    match entry.argument() {
        VIRTIO_DRIVER => nic::hand_over::<Virtio>(entry),
        E1000E_DRIVER => nic::hand_over::<E1000e>(entry),
        _ => Err(Failure::Entry),
    }
}

pub(super) fn thread(role: u64) -> ! {
    let served = match role {
        VIRTIO_DRIVER => serve::<Virtio>(),
        E1000E_DRIVER => serve::<E1000e>(),
        _ => Err(Failure::Entry),
    };
    witness_rt::exit(match served {
        Err(failure) => failure.exit_status(),
        Ok(never) => match never {},
    })
}

fn serve<N: Nic>() -> Result<Infallible, Failure> {
    let Lent {
        ring,
        mut data,
        channel,
        queue,
        mut nic,
    } = nic::take::<N>()?;
    let mut filters = Filters::receive(ring, &mut data, channel)?;
    let mut link = {
        let mut session = Session::over(Ring::mapped(ring));
        let (tenants, link) = network_setup::receive(&mut session, &mut data, channel)?;
        DriverSide::open(&mut session, &mut data, link, tenants)?
    };
    let mut waits = Waits::over(Ring::mapped(ring), queue);
    let mut frame = [0; MESSAGE_BYTES];
    loop {
        let received = nic.receive(|frame| deliver(&mut link, &mut filters, frame))?;
        let mut asleep = false;
        for (_, ring) in link.incoming.iter_mut().flatten() {
            asleep |= ring.publish();
        }
        let mut room = nic.room()?;
        let mut sent = false;
        while room != 0
            && let Some(message) = link
                .outgoing
                .pop(&mut frame)
                .map_err(network_link::broken)?
        {
            if message.kind != FRAME {
                return Err(Failure::Child);
            }
            nic.transmit(&frame[..message.length])?;
            room -= 1;
            sent = true;
        }
        if sent {
            nic.flush()?;
            asleep |= link.outgoing.release();
        }
        if asleep {
            network_link::raise(link.stack)?;
        }
        if received || sent {
            continue;
        }
        // With no room on the card, only the card can end the wait to send.
        let (awaited, empty) = if room == 0 {
            (Awaited::ArrivalOrRoom, true)
        } else {
            let empty = link.outgoing.prepare_sleep();
            (Awaited::Arrival, empty.map_err(network_link::broken)?)
        };
        if empty && !nic.arm(awaited)? {
            waits.sleep()?;
        }
        link.outgoing.end_sleep();
    }
}

fn deliver(link: &mut DriverSide, filters: &mut Filters, frame: &[u8]) -> Result<(), Failure> {
    let Some(destination) = frame.first_chunk().copied().map(MacAddress) else {
        return Ok(());
    };
    let broadcast = destination == MacAddress::BROADCAST;
    for (index, port) in link.incoming.iter_mut().enumerate() {
        let Some((tenant, ring)) = port else {
            continue;
        };
        if !broadcast && tenant.hardware != destination {
            continue;
        }
        if filters.pass(index, frame) && !ring.push(FRAME, frame).map_err(network_link::broken)? {
            ring.count_loss();
        }
        if !broadcast {
            break;
        }
    }
    Ok(())
}

// An operation that completes once a count of the kernel's differs from the last one seen.
struct Watch {
    opcode: Opcode,
    handle: u64,
    seen: u64,
    pending: Option<u32>,
}

impl Watch {
    const fn new(opcode: Opcode, handle: u64) -> Self {
        Self {
            opcode,
            handle,
            seen: 0,
            pending: None,
        }
    }

    const fn submission(&self, token: u32) -> Submission {
        let request = Submission::about(self.opcode, token, self.handle, 0);
        match self.opcode {
            Opcode::NetworkInterrupt => Submission {
                second: self.seen,
                ..request
            },
            _ => Submission {
                argument: self.seen,
                ..request
            },
        }
    }
}

// The ring with the card's interrupts and this process's event both pending on it.
struct Waits {
    ring: Ring,
    submitted: u32,
    completed: u32,
    watches: [Watch; 2],
}

impl Waits {
    // Takes over a ring nothing is pending on.
    fn over(ring: Ring, queue: u64) -> Self {
        let next = ring.submission_head();
        Self {
            ring,
            submitted: next,
            completed: next,
            watches: [
                Watch::new(Opcode::NetworkInterrupt, queue),
                Watch::new(Opcode::EventRead, 0),
            ],
        }
    }

    // Returns once either count has moved since the last return, so a move before the caller's last
    // look at its rings costs one more look and a later one cannot be missed.
    fn sleep(&mut self) -> Result<(), Failure> {
        let first = self.submitted;
        for watch in &mut self.watches {
            if watch.pending.is_none() {
                self.ring
                    .submit(self.submitted, watch.submission(self.submitted));
                watch.pending = Some(self.submitted);
                self.submitted = self.submitted.wrapping_add(1);
            }
        }
        if self.submitted != first {
            self.ring.publish_submission_tail(self.submitted);
            witness_rt::call(Call::RingEnter, 0);
        }
        if self.ring.completion_tail() == self.completed {
            witness_rt::call(Call::RingWait, self.completed.into());
        }
        while self.ring.completion_tail() != self.completed {
            let answer = self.ring.completion(self.completed);
            self.completed = self.completed.wrapping_add(1);
            self.ring.release_completion_head(self.completed);
            self.settle(answer)?;
        }
        Ok(())
    }

    fn settle(&mut self, answer: Completion) -> Result<(), Failure> {
        let watch = self
            .watches
            .iter_mut()
            .find(|watch| watch.pending == Some(answer.token))
            .ok_or(Failure::Ring)?;
        if answer.status != status::OK {
            return Err(Failure::Refused(watch.opcode, answer.status));
        }
        watch.pending = None;
        watch.seen = answer.value;
        Ok(())
    }
}
