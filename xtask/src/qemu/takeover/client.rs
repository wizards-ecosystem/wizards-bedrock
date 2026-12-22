use core::fmt;
use core::time::Duration;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::Instant;

use anyhow::{Context, Result, ensure};

use super::hub::{Hub, Strike};
use super::loss::Point;
use super::{Draw, SERVICE, SERVICE_PORT};

// A request is its payload's length, two bytes, and the payload.
const LENGTH_BYTES: usize = 2;
const LONGEST_PAYLOAD: u64 = 3000;
const ANSWER_BYTES: usize = 16;

const WARM_UP: usize = 500;
const SAMPLES: usize = 4000;
// Between two requests while no delay is measured, so that a joiner can catch up with the log.
const LONGEST_PAUSE_US: u64 = 20_000;
const RETRY: Duration = Duration::from_millis(200);

pub(super) enum Order {
    Measure,
    // Reach the loss's point again and again until it has fallen there.
    Lose(Strike),
    Finish,
}

pub(super) enum Word {
    Connected,
    Measured(Delay),
    // The service answers again after a loss, and this was the longest time between two answers.
    Recovered(Duration),
    // The state the server must have ended with.
    Finished(u64),
}

// From the first byte of a request to the last of its answer.
pub(super) struct Delay {
    median: Duration,
    p99: Duration,
}

impl Delay {
    fn of(mut delays: Vec<Duration>) -> Self {
        delays.sort_unstable();
        let at = |part: usize| delays[(delays.len() - 1) * part / 100];
        Self {
            median: at(50),
            p99: at(99),
        }
    }
}

impl fmt::Display for Delay {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "an answer took {} us in the median and {} us at p99 of {SAMPLES}",
            self.median.as_micros(),
            self.p99.as_micros()
        )
    }
}

// One connection from the first order to the last. It asks on between orders.
pub(super) fn converse(
    draw: Draw,
    hub: Arc<Hub>,
    orders: &Receiver<Order>,
    words: &Sender<Word>,
) -> Result<()> {
    let stream = connect()?;
    stream.set_nodelay(true).context("setting up the socket")?;
    let mut client = Client {
        stream,
        draw,
        hub,
        written: 0,
        answered_at: Instant::now(),
        took: Duration::ZERO,
        requests: 0,
        hash: 0xcbf2_9ce4_8422_2325,
    };
    // The check has ended when nobody listens.
    let _ = words.send(Word::Connected);
    loop {
        let word = match orders.try_recv() {
            Ok(Order::Measure) => {
                for _ in 0..WARM_UP {
                    client.ask()?;
                }
                let delays: Result<_> = (0..SAMPLES).map(|_| client.ask()).collect();
                Word::Measured(Delay::of(delays?))
            }
            Ok(Order::Lose(strike)) => Word::Recovered(client.lose(strike)?),
            Ok(Order::Finish) => {
                let _ = words.send(Word::Finished(client.finish()?));
                return Ok(());
            }
            Err(TryRecvError::Empty) => {
                client.ask()?;
                let pause = client.draw.below(LONGEST_PAUSE_US);
                std::thread::sleep(Duration::from_micros(pause));
                continue;
            }
            Err(TryRecvError::Disconnected) => return Ok(()),
        };
        let _ = words.send(word);
    }
}

// Until a machine answers for the service's address no packet of the connection has left.
#[expect(
    clippy::std_instead_of_core,
    reason = "core::io::ErrorKind is unstable"
)]
fn connect() -> Result<TcpStream> {
    loop {
        match TcpStream::connect((SERVICE, SERVICE_PORT)) {
            Err(error) if error.kind() == std::io::ErrorKind::HostUnreachable => {
                std::thread::sleep(RETRY);
            }
            answer => return answer.context("connecting to the service"),
        }
    }
}

struct Client {
    stream: TcpStream,
    draw: Draw,
    hub: Arc<Hub>,
    // As a sequence number counts.
    written: u32,
    answered_at: Instant,
    // The last answer.
    took: Duration,
    requests: u64,
    hash: u64,
}

impl Client {
    fn ask(&mut self) -> Result<Duration> {
        self.ask_until(None)?;
        Ok(self.took)
    }

    // Says whether the loss fell in this request.
    fn ask_until(&mut self, point: Option<Point>) -> Result<bool> {
        let length = self.draw.below(LONGEST_PAYLOAD) + 1;
        let mut request = (length as u16).to_le_bytes().to_vec();
        while request.len() < LENGTH_BYTES + length as usize {
            request.extend(self.draw.next().to_le_bytes());
        }
        request.truncate(LENGTH_BYTES + length as usize);
        self.requests += 1;
        for &byte in &request {
            self.hash = (self.hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }

        let mut answer = [0; ANSWER_BYTES];
        let mut has_struck = false;
        let started = Instant::now();
        let first = match point {
            Some(Point::Unfinished) => 1 + self.draw.below(request.len() as u64 - 1) as usize,
            _ => request.len(),
        };
        let (first, rest) = request.split_at(first);
        self.write(first)?;
        if !rest.is_empty() {
            has_struck = self.strike()?;
            self.write(rest)?;
        } else if point == Some(Point::Unanswered) {
            let pause = self.draw.below(self.took.as_nanos().max(1) as u64);
            while started.elapsed() < Duration::from_nanos(pause) {
                core::hint::spin_loop();
            }
            has_struck = self.strike()?;
        }
        self.stream
            .read_exact(&mut answer)
            .with_context(|| format!("waiting for answer {}", self.requests))?;
        self.took = started.elapsed();
        let expected = u128::from(self.requests) | u128::from(self.hash) << u64::BITS;
        ensure!(
            u128::from_le_bytes(answer) == expected,
            "answer {} is {:032x}, not {expected:032x}",
            self.requests,
            u128::from_le_bytes(answer)
        );
        self.answered_at = Instant::now();
        Ok(has_struck)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.written = self.written.wrapping_add(bytes.len() as u32);
        self.stream
            .write_all(bytes)
            .with_context(|| format!("sending request {}", self.requests))
    }

    // Before the answer to the request at hand.
    fn strike(&self) -> Result<bool> {
        let answered = (self.requests as usize - 1) * ANSWER_BYTES;
        self.hub.strike(self.written, answered)
    }

    fn lose(&mut self, strike: Strike) -> Result<Duration> {
        self.hub.arm(strike)?;
        let point = strike.planned.point;
        let mut silence;
        loop {
            let before = self.answered_at;
            let has_struck = match point {
                Point::Unfinished | Point::Unanswered => self.ask_until(Some(point))?,
                Point::Idle => {
                    let answered = self.requests as usize * ANSWER_BYTES;
                    let has_struck = self.hub.strike(self.written, answered)?;
                    self.ask()?;
                    has_struck
                }
                Point::Transfer => {
                    self.ask()?;
                    self.hub.has_struck()?
                }
            };
            silence = self.answered_at - before;
            if has_struck {
                break;
            }
        }
        while !self.hub.has_recovered()? {
            let before = self.answered_at;
            self.ask()?;
            silence = silence.max(self.answered_at - before);
        }
        Ok(silence)
    }

    fn finish(&mut self) -> Result<u64> {
        self.stream
            .shutdown(Shutdown::Write)
            .context("closing the sending side")?;
        let mut rest = Vec::new();
        self.stream
            .read_to_end(&mut rest)
            .context("waiting for the service to close")?;
        ensure!(
            rest.is_empty(),
            "{} bytes came after the last answer",
            rest.len()
        );
        println!("[xtask] takeover: {} requests were answered", self.requests);
        Ok((self.hash ^ self.requests) & ((1 << 48) - 1))
    }
}
