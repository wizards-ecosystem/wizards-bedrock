use core::fmt::{self, Write as _};
use core::str;

use native_abi::limits::TRACE_RINGS;
use native_abi::ring::{DATA_BYTES, Opcode, Submission};
use native_abi::witness::{AGREED, behaviour};
use native_abi::{Call, Rights, wait};
use trace_ring::{BYTES, Kind, Record};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootGrants, BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::terminal::Console;

const ROUNDS: usize = 3;
const PERIOD_NS: u64 = 10_000_000;
const CAPACITY: u64 = (DATA_BYTES / BYTES) as u64;
const LINE_BYTES: usize = 160;

// Printing the whole trace would fill it again, so a round prints the newest few and the counts.
const SHOWN: usize = 4;

// The trace handle leaves with the exporter; nobody else can read the trace after it.
pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    let trace = program.grants.trace.take().ok_or(Failure::Bootstrap)?;
    let console = match program.grants.console {
        Some(console) => {
            let rights = u64::from(Rights::WRITE.union(Rights::TRANSFER).bits());
            let copy = Submission::about(Opcode::Duplicate, 0, console, rights);
            Some(program.session.submit(copy)?.value)
        }
        None => None,
    };
    let exporter = program.spawn(Child {
        world: 0,
        argument: behaviour::TRACE_EXPORTER,
        stack_pages: STACK_PAGES,
        grants: Some(BootGrants {
            console,
            trace: Some(trace),
            ..BootGrants::default()
        }),
    })?;
    if program.wait(exporter)? != (wait::EXITED, AGREED) {
        return Err(Failure::Child);
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
struct Reader {
    position: u64,
    time: u64,
}

struct Drained {
    read: u64,
    lost: u64,
    newest: [Option<Record>; SHOWN],
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let (mut session, mut data, grants) = BootGrants::open(entry)?;
    let trace = grants.trace.ok_or(Failure::Bootstrap)?;
    let mut readers = [Reader::default(); TRACE_RINGS as usize];
    for round in 0..ROUNDS {
        let mut entered = false;
        if round != 0 {
            session.submit(Submission::simple(Opcode::Timer, 0, PERIOD_NS))?;
        }
        for (processor, reader) in readers.iter_mut().enumerate() {
            let drained = drain(
                &mut session,
                &data,
                (trace, processor),
                reader,
                &mut entered,
            )?;
            if let Some(console) = grants.console
                && drained.read + drained.lost != 0
            {
                print(
                    &mut session,
                    &mut data,
                    Console(console),
                    processor,
                    &drained,
                )?;
            }
        }
        // The timer and each read enter through the gate, so a trace that still records shows one.
        if !entered {
            return Err(Failure::Child);
        }
    }
    Ok(())
}

fn drain(
    session: &mut Session,
    data: &Data,
    (trace, processor): (u64, usize),
    reader: &mut Reader,
    entered: &mut bool,
) -> Result<Drained, Failure> {
    let mut drained = Drained {
        read: 0,
        lost: 0,
        newest: [None; SHOWN],
    };
    loop {
        let answer = session.submit(Submission {
            second: reader.position,
            ..Submission::about(Opcode::TraceRead, 0, trace, processor as u64).bytes(
                0,
                0,
                DATA_BYTES as u32,
            )
        })?;
        let read = answer
            .value
            .checked_sub(reader.position)
            .and_then(|passed| passed.checked_sub(answer.extra))
            .filter(|read| *read <= CAPACITY)
            .ok_or(Failure::Child)?;
        for index in 0..read as usize {
            let mut bytes = [0; BYTES];
            data.read(index * BYTES, &mut bytes);
            let record = Record::decode(&bytes)
                .filter(|record| {
                    usize::from(record.processor) == processor && record.time >= reader.time
                })
                .ok_or(Failure::Child)?;
            reader.time = record.time;
            *entered |= record.kind == Kind::Call && record.first == Call::RingEnter.number();
            drained.newest.rotate_left(1);
            drained.newest[SHOWN - 1] = Some(record);
        }
        reader.position = answer.value;
        drained.read += read;
        drained.lost += answer.extra;
        if read < CAPACITY {
            return Ok(drained);
        }
    }
}

fn print(
    session: &mut Session,
    data: &mut Data,
    console: Console,
    processor: usize,
    drained: &Drained,
) -> Result<(), Failure> {
    let Drained { read, lost, newest } = drained;
    let mut line = Line::default();
    writeln!(line, "trace p{processor}: {read} records, {lost} lost")
        .map_err(|_| Failure::Bootstrap)?;
    console.write(session, data, line.text()?)?;
    for record in newest.iter().flatten() {
        let mut line = Line::default();
        writeln!(line, "  {record}").map_err(|_| Failure::Bootstrap)?;
        console.write(session, data, line.text()?)?;
    }
    Ok(())
}

struct Line {
    bytes: [u8; LINE_BYTES],
    length: usize,
}

impl Default for Line {
    fn default() -> Self {
        Self {
            bytes: [0; LINE_BYTES],
            length: 0,
        }
    }
}

impl Line {
    fn text(&self) -> Result<&str, Failure> {
        str::from_utf8(&self.bytes[..self.length]).map_err(|_| Failure::Bootstrap)
    }
}

impl fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.length + text.len();
        self.bytes
            .get_mut(self.length..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.length = end;
        Ok(())
    }
}
