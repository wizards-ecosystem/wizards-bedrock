use core::convert::Infallible;

use native_abi::ring::{Opcode, status};
use native_abi::{Call, witness};
use witness_rt::{Entry, Ring};

use crate::boot_program::{BootProgram, Failure, Session};
use crate::gate::call;
use crate::mailbox::{self, FRAME, MAIL_BYTES, Patience};
use crate::nic::{self, Awaited, E1000e, Lent, Nic, Virtio};
use crate::{E1000E_NETWORK, MILLISECOND, VIRTIO_NETWORK, uptime};

trait TimedWait: Nic {
    const WAIT: Call;
}

impl TimedWait for Virtio {
    const WAIT: Call = Call::NetworkWait;
}

impl TimedWait for E1000e {
    const WAIT: Call = Call::E1000eWait;
}

// The channel that carries frames to and from the network, one per message, if there is a NIC.
pub(super) fn connect(program: &mut BootProgram) -> Result<Option<u64>, Failure> {
    let started = match nic::start::<Virtio>(program, VIRTIO_NETWORK, 0)? {
        None => nic::start::<E1000e>(program, E1000E_NETWORK, 0)?,
        started => started,
    };
    let Some((_, _, process, channel)) = started else {
        return Ok(None);
    };
    program.handle(Opcode::Close, process)?;
    Ok(Some(channel))
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    match entry.argument() {
        VIRTIO_NETWORK => nic::hand_over::<Virtio>(entry),
        E1000E_NETWORK => nic::hand_over::<E1000e>(entry),
        _ => Err(Failure::Entry),
    }
}

pub(super) fn thread(role: u64) -> ! {
    let served = match role {
        VIRTIO_NETWORK => serve::<Virtio>(),
        E1000E_NETWORK => serve::<E1000e>(),
        _ => Err(Failure::Entry),
    };
    witness_rt::exit(match served {
        Err(Failure::Refused(_, status::PEER_CLOSED)) => witness::AGREED,
        Err(failure) => failure.exit_status(),
        Ok(never) => match never {},
    })
}

fn serve<N: TimedWait>() -> Result<Infallible, Failure> {
    let Lent {
        ring,
        mut data,
        channel,
        queue,
        mut nic,
    } = nic::take::<N>()?;
    let mut session = Session::over(Ring::mapped(ring));
    let mut mail = [0; MAIL_BYTES];
    let mut sequence = 0;
    loop {
        // A full channel loses the frame, as a full switch port does.
        let received = nic.receive(|frame| {
            mailbox::send(&mut session, &mut data, channel, FRAME, frame).map(|_| ())
        })?;
        if nic.room()? != 0
            && let Some((FRAME, frame)) =
                mailbox::receive(&mut session, &mut data, channel, Patience::Poll, &mut mail)?
        {
            nic.transmit(frame)?;
            nic.flush()?;
        } else if !received && !nic.arm(Awaited::Arrival)? {
            let deadline = uptime().saturating_add(MILLISECOND);
            match call(N::WAIT, N::ADDRESSES, [queue, sequence, deadline, 0, 0]) {
                Ok(seen) => sequence = seen,
                Err(Failure::Refused(_, status::TIMED_OUT)) => {}
                Err(failure) => return Err(failure),
            }
        }
    }
}
