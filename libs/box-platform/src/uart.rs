const FIFO_BYTES: usize = 16;
const OUTPUT_BYTES: usize = 256;

mod register {
    pub(super) const DATA: u8 = 0;
    pub(super) const INTERRUPT_ENABLE: u8 = 1;
    pub(super) const INTERRUPT_CAUSE: u8 = 2;
    pub(super) const LINE_CONTROL: u8 = 3;
    pub(super) const MODEM_CONTROL: u8 = 4;
    pub(super) const LINE_STATUS: u8 = 5;
    pub(super) const MODEM_STATUS: u8 = 6;
}

mod enable {
    pub(super) const RECEIVED: u8 = 1;
    pub(super) const TRANSMITTER_EMPTY: u8 = 1 << 1;
    pub(super) const ALL: u8 = 0x0f;
}

mod cause {
    pub(super) const NONE: u8 = 1;
    pub(super) const TRANSMITTER_EMPTY: u8 = 0b010;
    pub(super) const RECEIVED: u8 = 0b100;
    pub(super) const FIFOS: u8 = 0b11 << 6;
}

mod fifo {
    pub(super) const ENABLE: u8 = 1;
    pub(super) const CLEAR_RECEIVE: u8 = 1 << 1;
}

mod line {
    pub(super) const DIVISOR_ACCESS: u8 = 1 << 7;
    pub(super) const DATA_READY: u8 = 1;
    pub(super) const TRANSMITTER_EMPTY: u8 = 0b11 << 5;
}

mod modem {
    pub(super) const DATA_TERMINAL_READY: u8 = 1;
    pub(super) const REQUEST_TO_SEND: u8 = 1 << 1;
    pub(super) const OUTPUTS: u8 = 0b11 << 2;
    pub(super) const LOOPBACK: u8 = 1 << 4;
    pub(super) const ALL: u8 = 0x1f;
    pub(super) const CLEAR_TO_SEND: u8 = 1 << 4;
    pub(super) const DATA_SET_READY: u8 = 1 << 5;
    pub(super) const CARRIER_DETECT: u8 = 1 << 7;
}

#[derive(Clone, Copy, Debug)]
struct Bytes<const N: usize> {
    bytes: [u8; N],
    first: usize,
    count: usize,
}

impl<const N: usize> Bytes<N> {
    const EMPTY: Self = Self {
        bytes: [0; N],
        first: 0,
        count: 0,
    };

    fn push(&mut self, byte: u8) -> bool {
        let free = self.count < N;
        if free {
            self.bytes[(self.first + self.count) % N] = byte;
            self.count += 1;
        }
        free
    }

    fn pop(&mut self) -> Option<u8> {
        self.count = self.count.checked_sub(1)?;
        let byte = self.bytes[self.first];
        self.first = (self.first + 1) % N;
        Some(byte)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Uart {
    output: Bytes<OUTPUT_BYTES>,
    input: Bytes<FIFO_BYTES>,
    transmitter_event: bool,
    interrupt_enable: u8,
    line_control: u8,
    modem_control: u8,
    divisor: [u8; 2],
    scratch: u8,
    fifos: bool,
}

impl Uart {
    pub(crate) const fn new() -> Self {
        Self {
            output: Bytes::EMPTY,
            input: Bytes::EMPTY,
            transmitter_event: false,
            interrupt_enable: 0,
            line_control: 0,
            modem_control: 0,
            divisor: [1, 0],
            scratch: 0,
            fifos: false,
        }
    }

    // Linux writes a whole FIFO after one look at the line status.
    fn transmitter_empty(&self) -> bool {
        self.output.count + FIFO_BYTES <= OUTPUT_BYTES
    }

    fn cause(&self) -> u8 {
        if self.input.count > 0 && self.interrupt_enable & enable::RECEIVED != 0 {
            cause::RECEIVED
        } else if self.transmitter_event && self.interrupt_enable & enable::TRANSMITTER_EMPTY != 0 {
            cause::TRANSMITTER_EMPTY
        } else {
            cause::NONE
        }
    }

    pub(crate) fn interrupt(&self) -> bool {
        self.cause() != cause::NONE
    }

    pub(crate) fn drain(&mut self, into: &mut [u8]) -> usize {
        let was_empty = self.transmitter_empty();
        let mut drained = 0;
        for slot in into {
            let Some(byte) = self.output.pop() else { break };
            *slot = byte;
            drained += 1;
        }
        self.transmitter_event |= !was_empty && self.transmitter_empty();
        drained
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) -> usize {
        bytes
            .iter()
            .take_while(|&&byte| self.input.push(byte))
            .count()
    }

    pub(crate) fn read(&mut self, offset: u8) -> u8 {
        let divisor_access = self.line_control & line::DIVISOR_ACCESS != 0;
        match offset {
            register::DATA if divisor_access => self.divisor[0],
            register::INTERRUPT_ENABLE if divisor_access => self.divisor[1],
            register::DATA => self.input.pop().unwrap_or(0),
            register::INTERRUPT_ENABLE => self.interrupt_enable,
            register::INTERRUPT_CAUSE => {
                let cause = self.cause();
                if cause == cause::TRANSMITTER_EMPTY {
                    self.transmitter_event = false;
                }
                cause | if self.fifos { cause::FIFOS } else { 0 }
            }
            register::LINE_CONTROL => self.line_control,
            register::MODEM_CONTROL => self.modem_control,
            register::LINE_STATUS => {
                let received = if self.input.count > 0 {
                    line::DATA_READY
                } else {
                    0
                };
                let transmitted = if self.transmitter_empty() {
                    line::TRANSMITTER_EMPTY
                } else {
                    0
                };
                received | transmitted
            }
            register::MODEM_STATUS => self.modem_status(),
            _ => self.scratch,
        }
    }

    fn modem_status(&self) -> u8 {
        if self.modem_control & modem::LOOPBACK == 0 {
            return modem::CLEAR_TO_SEND | modem::DATA_SET_READY | modem::CARRIER_DETECT;
        }
        let mut status = (self.modem_control & modem::OUTPUTS) << 4;
        if self.modem_control & modem::REQUEST_TO_SEND != 0 {
            status |= modem::CLEAR_TO_SEND;
        }
        if self.modem_control & modem::DATA_TERMINAL_READY != 0 {
            status |= modem::DATA_SET_READY;
        }
        status
    }

    pub(crate) fn write(&mut self, offset: u8, value: u8) {
        let divisor_access = self.line_control & line::DIVISOR_ACCESS != 0;
        match offset {
            register::DATA if divisor_access => self.divisor[0] = value,
            register::INTERRUPT_ENABLE if divisor_access => self.divisor[1] = value,
            register::DATA => {
                if self.modem_control & modem::LOOPBACK != 0 {
                    self.input.push(value);
                } else {
                    self.output.push(value);
                }
                self.transmitter_event = self.transmitter_empty();
            }
            register::INTERRUPT_ENABLE => {
                let enabled = value & !self.interrupt_enable;
                self.interrupt_enable = value & enable::ALL;
                if enabled & enable::TRANSMITTER_EMPTY != 0 {
                    self.transmitter_event = self.transmitter_empty();
                }
            }
            register::INTERRUPT_CAUSE => {
                self.fifos = value & fifo::ENABLE != 0;
                if value & fifo::CLEAR_RECEIVE != 0 {
                    self.input = Bytes::EMPTY;
                }
            }
            register::LINE_CONTROL => self.line_control = value,
            register::MODEM_CONTROL => self.modem_control = value & modem::ALL,
            register::LINE_STATUS | register::MODEM_STATUS => {}
            _ => self.scratch = value,
        }
    }
}
