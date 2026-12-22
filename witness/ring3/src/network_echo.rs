use native_abi::witness::echoed::{ECHO_PORT, Report, STOP, TERM};
use socket_abi::{AREAS, Area, TEXT_BYTES};
use witness_rt::Entry;

use crate::boot_program::Failure;
use crate::network_client::{Client, Read};

// Returns to each peer the bytes it sends, until the peer finishes.
pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut echo = Echo::over(Client::open(entry)?);
    let listener = echo.listen()?;
    echo.serve(listener, usize::MAX)?;
    echo.stop()
}

// Hands the listener to the next program and ends with the last connection of its own.
pub(super) fn run_first(entry: &Entry) -> Result<u64, Failure> {
    let (client, successor) = Client::open_paired(entry)?;
    let mut echo = Echo::over(client);
    let listener = echo.listen()?;
    echo.serve(listener, TERM)?;
    if !echo.client.give_listener(listener, successor)? {
        echo.serve(listener, usize::MAX)?;
        return echo.stop();
    }
    echo.finish()?;
    echo.client.wait_until_taken(successor)?;
    Ok(Report::HandedOn.encode())
}

pub(super) fn run_next(entry: &Entry) -> Result<u64, Failure> {
    let (mut client, predecessor) = Client::open_paired(entry)?;
    let listener = client.take_listener(predecessor)?;
    let mut echo = Echo::over(client);
    echo.serve(listener, usize::MAX)?;
    echo.stop()
}

struct Echo {
    client: Client,
    open: [bool; AREAS],
    bytes: [u8; TEXT_BYTES],
    stopping: bool,
}

impl Echo {
    const fn over(client: Client) -> Self {
        Self {
            client,
            open: [false; AREAS],
            bytes: [0; TEXT_BYTES],
            stopping: false,
        }
    }

    fn listen(&mut self) -> Result<u64, Failure> {
        self.client.listen(ECHO_PORT)?.map_err(|_| Failure::Child)
    }

    // Returns once it has accepted `count` connections or a peer has asked it to stop. Some may still
    // be open.
    fn serve(&mut self, listener: u64, mut count: usize) -> Result<(), Failure> {
        loop {
            while count > 0
                && !self.stopping
                && let Some(area) = self.client.accept(listener)?
            {
                self.open[area.index()] = true;
                count -= 1;
            }
            if count == 0 || self.stopping {
                return Ok(());
            }
            self.pass()?;
            self.client.wait()?;
        }
    }

    fn stop(&mut self) -> Result<u64, Failure> {
        self.finish()?;
        Ok(Report::Stopped.encode())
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
                self.open[area.index()] = self.echo(area)?;
            }
        }
        Ok(())
    }

    // Answers whether the connection stays open.
    fn echo(&mut self, area: Area) -> Result<bool, Failure> {
        let Self {
            client,
            bytes,
            stopping,
            ..
        } = self;
        while client.has_room(area)? {
            match client.read(area, bytes)? {
                Read::Nothing => return Ok(true),
                Read::Bytes(length) if bytes[..length] != STOP => {
                    client.write(area, &bytes[..length])?;
                }
                end @ (Read::Bytes(_) | Read::Finished) => {
                    *stopping |= matches!(end, Read::Bytes(_));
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
}
