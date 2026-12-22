use net_core::stack::{FRAME_BYTES, Frame, Interface};
use packet_ring::Consumer;

use crate::boot_program::{BootProgram, Failure};
use crate::network_filter::Offered;
use crate::network_link::{self, FRAME, Shared, StackSide, broken};
use crate::network_setup::{self, TENANTS};
use crate::nic::{self, E1000e, Virtio};
use crate::{E1000E_DRIVER, VIRTIO_DRIVER};

// Whose frames an arrival ring holds.
#[derive(Clone, Copy)]
pub(super) enum Receiver {
    Service,
    Own,
}

// The rings to the driver in its own world, and what this side owes them.
pub(super) struct Card {
    side: StackSide,
    has_sent: bool,
    has_taken: bool,
}

impl Card {
    pub(super) fn start(
        program: &mut BootProgram,
        receivers: [Interface; 2],
    ) -> Result<Self, Failure> {
        let started = match nic::start::<Virtio>(program, VIRTIO_DRIVER, 0)? {
            None => nic::start::<E1000e>(program, E1000E_DRIVER, 0)?,
            started => started,
        };
        let (_, _, _, driver) = started.ok_or(Failure::Child)?;
        let link = program.handle(native_abi::ring::Opcode::ChannelCreate, 0)?;
        let (session, data) = (&mut program.session, &mut program.data);
        Offered::send(session, data, driver, &[None; 2], 0)?;
        network_setup::send(session, data, driver, &receivers, link.extra)?;
        let mut tenants = [None; TENANTS];
        for (tenant, receiver) in tenants.iter_mut().zip(receivers) {
            *tenant = Some(receiver);
        }
        Ok(Self {
            side: StackSide::open(session, data, link.value, tenants)?,
            has_sent: false,
            has_taken: false,
        })
    }

    fn arrivals(&mut self, of: Receiver) -> Result<&mut Consumer<Shared>, Failure> {
        let port = self.side.incoming.get_mut(of as usize);
        let port = port.and_then(Option::as_mut).ok_or(Failure::Child)?;
        Ok(&mut port.1)
    }

    pub(super) fn take(
        &mut self,
        of: Receiver,
        frame: &mut [u8; network_link::MESSAGE_BYTES],
    ) -> Result<Option<usize>, Failure> {
        let Some(message) = self.arrivals(of)?.pop(frame).map_err(broken)? else {
            return Ok(None);
        };
        if message.kind != FRAME {
            return Err(Failure::Child);
        }
        self.has_taken = true;
        // The card takes nothing longer from the wire than a frame.
        Ok(Some(message.length.min(FRAME_BYTES)))
    }

    pub(super) fn has_room(&mut self) -> Result<bool, Failure> {
        self.side.outgoing.has_room().map_err(broken)
    }

    pub(super) fn send(&mut self, frame: &Frame, length: usize) -> Result<bool, Failure> {
        let bytes = frame.get(..length).ok_or(Failure::Child)?;
        let sent = self.side.outgoing.push(FRAME, bytes).map_err(broken)?;
        self.has_sent |= sent;
        Ok(sent)
    }

    // Shows the driver what was sent and what was taken since the last call.
    pub(super) fn flush(&mut self) -> Result<(), Failure> {
        let mut asleep = false;
        if core::mem::take(&mut self.has_sent) {
            asleep |= self.side.outgoing.publish();
        }
        if core::mem::take(&mut self.has_taken) {
            for (_, arrivals) in self.side.incoming.iter_mut().flatten() {
                asleep |= arrivals.release();
            }
        }
        if asleep {
            network_link::raise(self.side.driver)?;
        }
        Ok(())
    }

    // Asks for a raise. Answers whether there is still nothing to do with the rings: `for_service`
    // says that a frame for the service could be used, `for_room` that one waits for the card.
    pub(super) fn prepare_sleep(
        &mut self,
        for_service: bool,
        for_room: bool,
    ) -> Result<bool, Failure> {
        let own = self.arrivals(Receiver::Own)?;
        let mut idle = own.prepare_sleep().map_err(broken)?;
        if for_service {
            let service = self.arrivals(Receiver::Service)?;
            idle &= service.prepare_sleep().map_err(broken)?;
        }
        if for_room {
            idle &= self.side.outgoing.prepare_sleep().map_err(broken)?;
        }
        Ok(idle)
    }

    pub(super) fn end_sleep(&mut self) {
        self.side.outgoing.end_sleep();
        for (_, arrivals) in self.side.incoming.iter_mut().flatten() {
            arrivals.end_sleep();
        }
    }
}
