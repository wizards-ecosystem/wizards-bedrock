use socket_abi::{AREAS, Area, TEXT_BYTES};
use witness_rt::Entry;

use crate::boot_program::Failure;
use crate::network_client::{Client, Read};

const PORT: u16 = 7;

// Returns to each peer the bytes it sends, until the peer finishes.
pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut client = Client::open(entry)?;
    let listener = client.listen(PORT)?.map_err(|_| Failure::Child)?;
    let mut open = [false; AREAS];
    let mut bytes = [0; TEXT_BYTES];
    loop {
        while let Some(area) = client.accept(listener)? {
            open[area.index()] = true;
        }
        for area in Area::ALL {
            if open[area.index()] {
                open[area.index()] = echo(&mut client, area, &mut bytes)?;
            }
        }
        client.wait()?;
    }
}

// Answers whether the connection stays open.
fn echo(client: &mut Client, area: Area, bytes: &mut [u8; TEXT_BYTES]) -> Result<bool, Failure> {
    while client.has_room(area)? {
        match client.read(area, bytes)? {
            Read::Nothing => return Ok(true),
            Read::Bytes(length) => client.write(area, &bytes[..length])?,
            Read::Finished => {
                client.shutdown(area)?;
                client.close(area)?;
                return Ok(false);
            }
            Read::Broken => {
                client.close(area)?;
                return Ok(false);
            }
        }
    }
    Ok(true)
}
