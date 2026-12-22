use socket_abi::{AREAS, Area, TEXT_BYTES};
use witness_rt::Entry;

use crate::boot_program::Failure;
use crate::network_client::{Client, Read};

const PORT: u16 = 7;
// A program with a successor accepts this many before it hands its listener on.
const TERM: usize = 16;

// Returns to each peer the bytes it sends, until the peer finishes.
pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut echo = Echo::over(Client::open(entry)?);
    let listener = echo.listen()?;
    echo.serve(listener, usize::MAX)?;
    Ok(0)
}

// Hands the listener to the next program and ends with the last connection of its own.
pub(super) fn run_first(entry: &Entry) -> Result<u64, Failure> {
    let (client, successor) = Client::open_paired(entry)?;
    let mut echo = Echo::over(client);
    let listener = echo.listen()?;
    echo.serve(listener, TERM)?;
    if !echo.client.give_listener(listener, successor)? {
        echo.serve(listener, usize::MAX)?;
    }
    echo.finish()?;
    echo.client.wait_until_taken(successor)?;
    Ok(0)
}

pub(super) fn run_next(entry: &Entry) -> Result<u64, Failure> {
    let (mut client, predecessor) = Client::open_paired(entry)?;
    let listener = client.take_listener(predecessor)?;
    Echo::over(client).serve(listener, usize::MAX)?;
    Ok(0)
}

struct Echo {
    client: Client,
    open: [bool; AREAS],
    bytes: [u8; TEXT_BYTES],
}

impl Echo {
    const fn over(client: Client) -> Self {
        Self {
            client,
            open: [false; AREAS],
            bytes: [0; TEXT_BYTES],
        }
    }

    fn listen(&mut self) -> Result<u64, Failure> {
        self.client.listen(PORT)?.map_err(|_| Failure::Child)
    }

    // Returns once it has accepted `count` connections, which may still be open.
    fn serve(&mut self, listener: u64, mut count: usize) -> Result<(), Failure> {
        loop {
            while count > 0
                && let Some(area) = self.client.accept(listener)?
            {
                self.open[area.index()] = true;
                count -= 1;
            }
            if count == 0 {
                return Ok(());
            }
            self.pass()?;
            self.client.wait()?;
        }
    }

    // Returns once every connection has ended.
    fn finish(&mut self) -> Result<(), Failure> {
        loop {
            self.pass()?;
            if self.client.is_vacant() {
                return Ok(());
            }
            self.client.wait()?;
        }
    }

    fn pass(&mut self) -> Result<(), Failure> {
        for area in Area::ALL {
            if self.open[area.index()] {
                self.open[area.index()] = echo(&mut self.client, area, &mut self.bytes)?;
            }
        }
        Ok(())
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
