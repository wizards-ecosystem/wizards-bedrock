use crate::{
    ACPI_TABLE_BYTES, ACPI_TABLES, BlockAccess, BlockOperation, Device, Effect, Facts, Fault,
    GENERATION_ID, GuestMemory, Outcome, Platform, Request, Width, Work, write_acpi_tables,
};

const RAM_BYTES: usize = 0x10_0000;
const DESCRIPTORS: u64 = 0x1000;
const AVAILABLE: u64 = 0x2000;
const USED: u64 = 0x3000;
const HEADERS: u64 = 0x4000;
const TABLE: u64 = 0x5000;
const STATUSES: u64 = 0x6000;
const DATA: u64 = 0x8000;
const QUEUE_SIZE: u16 = 8;
const NEXT: u16 = 1;
const WRITE: u16 = 2;
const INDIRECT: u16 = 4;
const NEEDS_RESET: u32 = 64;
const VECTOR_BASE: u8 = 0x30;

struct Ram(Vec<u8>);

impl Ram {
    fn new() -> Self {
        Self(vec![0; RAM_BYTES])
    }

    fn descriptor(&mut self, table: u64, index: u64, address: u64, bytes: u32, link: (u16, u16)) {
        let at = table + index * 16;
        self.put(at, &address.to_le_bytes());
        self.put(at + 8, &bytes.to_le_bytes());
        self.put(at + 12, &link.0.to_le_bytes());
        self.put(at + 14, &link.1.to_le_bytes());
    }

    fn publish(&mut self, heads: &[u16]) {
        for (at, head) in (AVAILABLE + 4..).step_by(2).zip(heads) {
            self.put(at, &head.to_le_bytes());
        }
        self.put(AVAILABLE + 2, &(heads.len() as u16).to_le_bytes());
    }

    fn put(&mut self, at: u64, bytes: &[u8]) {
        self.write(at, bytes).expect("a test address is in RAM");
    }

    fn take<const N: usize>(&self, at: u64) -> [u8; N] {
        let mut bytes = [0; N];
        self.read(at, &mut bytes).expect("a test address is in RAM");
        bytes
    }
}

impl GuestMemory for Ram {
    fn read(&self, address: u64, into: &mut [u8]) -> Result<(), Fault> {
        let at = usize::try_from(address).map_err(|_| Fault)?;
        let end = at.checked_add(into.len()).ok_or(Fault)?;
        into.copy_from_slice(self.0.get(at..end).ok_or(Fault)?);
        Ok(())
    }

    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Fault> {
        let at = usize::try_from(address).map_err(|_| Fault)?;
        let end = at.checked_add(bytes.len()).ok_or(Fault)?;
        self.0.get_mut(at..end).ok_or(Fault)?.copy_from_slice(bytes);
        Ok(())
    }
}

struct Guest {
    platform: Platform,
    ram: Ram,
}

impl Guest {
    fn new(device: Device) -> Self {
        let mut guest = Self {
            platform: Platform::new([None, Some(device), None], None, 0, 0),
            ram: Ram::new(),
        };
        guest.start_interrupts();
        guest
    }

    fn input(&mut self, port: u16, width: Width) -> u32 {
        self.platform.read_port(port, width, 0)
    }

    fn output(&mut self, port: u16, width: Width, value: u32) {
        assert_eq!(
            self.platform.write_port(port, width, value, 0),
            Effect::Nothing,
            "port {port:#x} raised an effect"
        );
    }

    fn start_interrupts(&mut self) {
        for (command, data, base, cascade) in [
            (0x20, 0x21, VECTOR_BASE, 4),
            (0xa0, 0xa1, VECTOR_BASE + 8, 2),
        ] {
            self.output(command, Width::Byte, 0x11);
            for value in [base, cascade, 1, 0] {
                self.output(data, Width::Byte, u32::from(value));
            }
        }
    }

    fn configuration(&mut self, register: u32) -> u32 {
        self.output(0xcf8, Width::Long, 1 << 31 | 2 << 11 | register);
        self.input(0xcfc, Width::Long)
    }

    // Finds the regions as a driver does, moves the window, and starts one queue.
    fn start_device(&mut self) -> [u16; 5] {
        self.configuration(0x10);
        self.output(0xcfc, Width::Long, u32::MAX);
        assert_eq!(self.configuration(0x10), 0xffff_ff01, "window size");
        self.output(0xcfc, Width::Long, 0xd000);
        assert_eq!(
            self.input(0xc400, Width::Long),
            u32::MAX,
            "the old window still answers"
        );
        let mut regions = [0; 5];
        let mut at = self.configuration(0x34);
        while at != 0 {
            let head = self.configuration(at);
            regions[(head >> 24) as usize] = 0xd000 + self.configuration(at + 8) as u16;
            at = head >> 8 & 0xff;
        }
        let common = regions[1];
        self.output(common + 20, Width::Byte, 3);
        self.output(common + 8, Width::Long, 1);
        self.output(common + 12, Width::Long, 1);
        self.output(common + 20, Width::Byte, 11);
        assert_eq!(self.input(common + 20, Width::Byte), 11, "features refused");
        self.output(common + 24, Width::Word, u32::from(QUEUE_SIZE));
        for (offset, ring) in [(32, DESCRIPTORS), (40, AVAILABLE), (48, USED)] {
            self.output(common + offset, Width::Long, ring as u32);
            self.output(common + offset + 4, Width::Long, 0);
        }
        self.output(common + 28, Width::Word, 1);
        self.output(common + 20, Width::Byte, 15);
        regions
    }

    fn request(&mut self) -> Option<Request> {
        self.platform.next_request(&mut self.ram, 1, 0)
    }
}

fn disk() -> Device {
    Device::Block {
        sectors: 100,
        access: BlockAccess::ReadWrite,
    }
}

#[test]
fn a_hostile_descriptor_chain_stops_the_device() {
    type Setup = fn(&mut Ram);
    let cases: [(&str, Setup); 9] = [
        ("loop", |ram| {
            ram.descriptor(DESCRIPTORS, 0, HEADERS, 16, (NEXT, 1));
            ram.descriptor(DESCRIPTORS, 1, DATA, 16, (NEXT, 0));
            ram.publish(&[0]);
        }),
        ("next outside the table", |ram| {
            ram.descriptor(DESCRIPTORS, 0, HEADERS, 16, (NEXT, QUEUE_SIZE));
            ram.publish(&[0]);
        }),
        ("head outside the table", |ram| ram.publish(&[QUEUE_SIZE])),
        ("too many heads", |ram| {
            ram.put(AVAILABLE + 2, &(QUEUE_SIZE + 1).to_le_bytes());
        }),
        ("readable after writable", |ram| {
            ram.descriptor(DESCRIPTORS, 0, DATA, 16, (NEXT | WRITE, 1));
            ram.descriptor(DESCRIPTORS, 1, HEADERS, 16, (0, 0));
            ram.publish(&[0]);
        }),
        ("nested indirect table", |ram| {
            ram.descriptor(DESCRIPTORS, 0, TABLE, 16, (INDIRECT, 0));
            ram.descriptor(TABLE, 0, TABLE, 16, (INDIRECT, 0));
            ram.publish(&[0]);
        }),
        ("oversized indirect table", |ram| {
            ram.descriptor(DESCRIPTORS, 0, 0, !15, (INDIRECT, 0));
            ram.publish(&[0]);
        }),
        ("wrapping address", |ram| {
            ram.descriptor(DESCRIPTORS, 0, HEADERS, 16, (NEXT, 1));
            ram.descriptor(DESCRIPTORS, 1, u64::MAX, 513, (WRITE, 0));
            ram.publish(&[0]);
        }),
        ("header outside memory", |ram| {
            ram.descriptor(DESCRIPTORS, 0, RAM_BYTES as u64, 16, (NEXT, 1));
            ram.descriptor(DESCRIPTORS, 1, STATUSES, 1, (WRITE, 0));
            ram.publish(&[0]);
        }),
    ];
    for (name, setup) in cases {
        let mut guest = Guest::new(disk());
        let common = guest.start_device()[1];
        setup(&mut guest.ram);
        assert!(guest.request().is_none(), "{name} produced work");
        assert_ne!(
            guest.input(common + 20, Width::Byte) & NEEDS_RESET,
            0,
            "{name} left the device running"
        );
    }
}

#[test]
fn block_requests_finish_out_of_order_through_the_registers() {
    let mut guest = Guest::new(disk());
    let [_, _, notify, isr, _] = guest.start_device();
    let ram = &mut guest.ram;
    ram.put(HEADERS + 8, &7u64.to_le_bytes());
    ram.put(HEADERS + 16, &1u32.to_le_bytes());
    ram.put(HEADERS + 24, &9u64.to_le_bytes());
    ram.put(HEADERS + 32, &1u32.to_le_bytes());
    ram.put(HEADERS + 40, &100u64.to_le_bytes());
    ram.put(DATA + 0x1000, &[0xab; 512]);
    ram.put(STATUSES, &[0xff; 3]);
    ram.descriptor(DESCRIPTORS, 3, TABLE, 64, (INDIRECT, 0));
    ram.descriptor(TABLE, 0, HEADERS, 16, (NEXT, 1));
    ram.descriptor(TABLE, 1, DATA, 300, (NEXT | WRITE, 2));
    ram.descriptor(TABLE, 2, DATA + 0x800, 724, (NEXT | WRITE, 3));
    ram.descriptor(TABLE, 3, STATUSES, 1, (WRITE, 0));
    ram.descriptor(DESCRIPTORS, 0, HEADERS + 16, 16, (NEXT, 1));
    ram.descriptor(DESCRIPTORS, 1, DATA + 0x1000, 512, (NEXT, 2));
    ram.descriptor(DESCRIPTORS, 2, STATUSES + 1, 1, (WRITE, 0));
    ram.descriptor(DESCRIPTORS, 4, HEADERS + 32, 16, (NEXT, 5));
    ram.descriptor(DESCRIPTORS, 5, DATA + 0x1000, 512, (NEXT, 6));
    ram.descriptor(DESCRIPTORS, 6, STATUSES + 2, 1, (WRITE, 0));
    ram.publish(&[3, 0, 4]);

    assert_eq!(
        guest.platform.write_port(notify, Width::Word, 0, 0),
        Effect::QueueNotified {
            device: 1,
            queue: 0
        }
    );
    let read = guest.request().expect("the read is well formed");
    let write = guest.request().expect("the write is well formed");
    assert!(
        guest.request().is_none(),
        "a write past the end reached the backend"
    );
    assert!(matches!(
        (read.work, write.work),
        (
            Work::Block(BlockOperation::Read {
                sector: 7,
                sectors: 2
            }),
            Work::Block(BlockOperation::Write {
                sector: 9,
                sectors: 1
            })
        )
    ));

    let mut stored = [0; 512];
    write
        .data
        .read(&guest.ram, 0, &mut stored)
        .expect("the payload is in RAM");
    assert_eq!(stored, [0xab; 512]);
    let done = Outcome::Done { written: 0 };
    guest.platform.finish(&mut guest.ram, write.token, done);
    read.data
        .write(&mut guest.ram, 299, &[1, 2])
        .expect("the buffer is in RAM");
    let done = Outcome::Done { written: 1024 };
    guest.platform.finish(&mut guest.ram, read.token, done);

    assert_eq!(guest.ram.take::<1>(DATA + 299), [1]);
    assert_eq!(guest.ram.take::<1>(DATA + 0x800), [2]);
    assert_eq!(guest.ram.take::<3>(STATUSES), [0, 0, 1]);
    assert_eq!(guest.ram.take::<2>(USED + 2), [3, 0]);
    let used = [(4, 1), (0, 1), (3, 1025)].map(|(head, bytes): (u32, u32)| {
        let [a, b, c, d] = head.to_le_bytes();
        let [e, f, g, h] = bytes.to_le_bytes();
        [a, b, c, d, e, f, g, h]
    });
    assert_eq!(guest.ram.take::<24>(USED + 4), *used.as_flattened());

    assert_eq!(
        guest.platform.acknowledge_interrupt(),
        Some(VECTOR_BASE + 10)
    );
    assert_eq!(guest.input(isr, Width::Byte), 1);
    guest.output(0xa0, Width::Byte, 0x62);
    guest.output(0x20, Width::Byte, 0x62);
    assert!(
        !guest.platform.interrupt_pending(),
        "reading the interrupt status left the line high"
    );
}

#[test]
fn interrupts_nest_by_priority_and_level_lines_repeat() {
    let mut guest = Guest::new(disk());
    guest
        .platform
        .change_generation(&mut guest.ram, [7; 16])
        .expect("the identifier is in RAM");
    assert!(!guest.platform.interrupt_pending(), "the event is disabled");
    guest.output(0x60d, Width::Byte, 1);
    assert_eq!(
        guest.platform.acknowledge_interrupt(),
        Some(VECTOR_BASE + 9)
    );
    assert!(!guest.platform.interrupt_pending(), "line 9 is in service");

    guest.output(0x43, Width::Byte, 0x38);
    guest.output(0x40, Width::Byte, 1);
    guest.output(0x40, Width::Byte, 0);
    guest.platform.advance(1_000_000);
    assert_eq!(
        guest.platform.acknowledge_interrupt(),
        Some(VECTOR_BASE),
        "line 0 outranks the cascade"
    );
    guest.output(0x20, Width::Byte, 0x60);
    assert!(!guest.platform.interrupt_pending(), "an edge repeated");

    for port in [0xa0, 0x20] {
        guest.output(port, Width::Byte, 0x20);
    }
    assert_eq!(
        guest.platform.acknowledge_interrupt(),
        Some(VECTOR_BASE + 9),
        "a level line did not repeat"
    );
    guest.output(0x60c, Width::Byte, 1);
    for port in [0xa0, 0x20] {
        guest.output(port, Width::Byte, 0x20);
    }
    assert_eq!(guest.platform.acknowledge_interrupt(), None);
}

#[test]
fn each_message_of_an_owned_device_interrupts_once() {
    const LINE: u8 = 12;
    let mut guest = Guest::new(disk());
    let mut bars = [(0, 0); 6];
    bars[0] = (0xe000_0004, 0x4000);
    let facts = Facts {
        identity: 0x0010_1b36,
        class: 0x0108_0202,
        subsystem: 0x1100_1af4,
        bars,
    };
    guest.platform = Platform::new([None; 3], Some(facts), 0, 0);
    guest.start_interrupts();
    let select = |register: u32| 1 << 31 | 4 << 11 | register;
    for (register, sized) in [(0x10, 0xffff_c004), (0x14, u32::MAX), (0x18, 0)] {
        guest.output(0xcf8, Width::Long, select(register));
        guest.output(0xcfc, Width::Long, u32::MAX);
        assert_eq!(guest.input(0xcfc, Width::Long), sized, "{register:#x}");
    }

    let vector = Some(VECTOR_BASE + LINE);
    guest.platform.raise_message();
    assert_eq!(guest.platform.acknowledge_interrupt(), vector);
    guest.platform.raise_message();
    assert_eq!(guest.platform.acknowledge_interrupt(), None, "in service");
    for port in [0xa0, 0x20] {
        guest.output(port, Width::Byte, 0x20);
    }
    assert_eq!(guest.platform.acknowledge_interrupt(), vector, "lost");
    for port in [0xa0, 0x20] {
        guest.output(port, Width::Byte, 0x20);
    }
    assert!(!guest.platform.interrupt_pending(), "repeated");

    guest.output(0xcf8, Width::Long, select(4));
    guest.output(0xcfc, Width::Long, 1 << 10);
    guest.platform.raise_message();
    assert!(!guest.platform.interrupt_pending(), "disabled");
    guest.output(0xcfc, Width::Long, 0);
    assert_eq!(guest.platform.acknowledge_interrupt(), vector, "enabled");
}

#[test]
fn the_timer_interrupts_at_its_deadline() {
    let mut guest = Guest::new(disk());
    let load = |guest: &mut Guest, control, now| {
        for (port, value) in [(0x43, control), (0x40, 0xa9), (0x40, 0x04)] {
            let effect = guest.platform.write_port(port, Width::Byte, value, now);
            assert_eq!(effect, Effect::Nothing);
        }
    };
    load(&mut guest, 0x34, 5_000);
    let period = 1_000_000_000 * 0x4a9u64;
    for tick in 1..=3 {
        let due = 5_000 + (tick * period).div_ceil(1_193_182);
        assert_eq!(guest.platform.next_deadline(), Some(due));
        guest.platform.advance(due - 1);
        assert!(!guest.platform.interrupt_pending(), "tick {tick} was early");
        guest.platform.advance(due);
        assert_eq!(guest.platform.acknowledge_interrupt(), Some(VECTOR_BASE));
        guest.output(0x20, Width::Byte, 0x20);
    }

    load(&mut guest, 0x38, 3_500_000);
    let due = 3_500_000 + period.div_ceil(1_193_182);
    assert_eq!(guest.platform.next_deadline(), Some(due));
    guest.platform.advance(due + 1);
    assert_eq!(guest.platform.acknowledge_interrupt(), Some(VECTOR_BASE));
    guest.output(0x20, Width::Byte, 0x20);
    assert_eq!(guest.platform.next_deadline(), None);

    load(&mut guest, 0x34, 10_000_000);
    guest.platform.advance(12_000_000);
    assert_eq!(guest.platform.acknowledge_interrupt(), Some(VECTOR_BASE));
    for (port, value, now) in [
        (0x21, 1, 12_000_000),
        (0x20, 0x20, 12_000_000),
        (0x21, 0, 20_000_000),
    ] {
        let effect = guest.platform.write_port(port, Width::Byte, value, now);
        assert_eq!(effect, Effect::Nothing);
    }
    guest.platform.advance(20_000_000);
    assert!(!guest.platform.interrupt_pending(), "ticks piled up");
    assert_eq!(guest.platform.next_deadline(), Some(28_000_000));
    guest.platform.advance(28_000_000);
    assert_eq!(guest.platform.acknowledge_interrupt(), Some(VECTOR_BASE));
}

struct Aml<'a> {
    bytes: &'a [u8],
    names: Vec<String>,
}

impl<'a> Aml<'a> {
    fn cut(&mut self, bytes: usize) -> &'a [u8] {
        let (head, rest) = self.bytes.split_at(bytes);
        self.bytes = rest;
        head
    }

    fn text(&mut self, bytes: usize) -> String {
        String::from_utf8(self.cut(bytes).to_vec()).expect("names are ASCII")
    }

    fn body(&mut self) -> &'a [u8] {
        let [low, high] = [self.bytes[0], self.bytes[1]];
        assert_eq!(low >> 4, 4, "a length is not in the two-byte form");
        let length = usize::from(low & 15) | usize::from(high) << 4;
        &self.cut(length)[2..]
    }

    fn value(&mut self) {
        match self.cut(1)[0] {
            0x0a => {
                self.cut(1);
            }
            0x0c => {
                self.cut(4);
            }
            0x0d => {
                let end = self.bytes.iter().position(|&byte| byte == 0);
                self.cut(end.expect("the string ends") + 1);
            }
            0x11 => {
                let body = self.body();
                let declared = u32::from_le_bytes([body[1], body[2], body[3], body[4]]);
                assert_eq!(body.len() - 5, declared as usize, "buffer size");
            }
            0x12 => {
                let body = self.body();
                let mut elements = Aml {
                    bytes: &body[1..],
                    names: Vec::new(),
                };
                (0..body[0]).for_each(|_| elements.value());
                assert!(elements.bytes.is_empty(), "a package holds extra bytes");
            }
            opcode => panic!("unknown data opcode {opcode:#x}"),
        }
    }

    fn terms(&mut self, scope: &str) {
        while !self.bytes.is_empty() {
            let (opcode, name_bytes) = match self.cut(1)[0] {
                0x08 => {
                    let name = self.text(4);
                    self.names.push(format!("{scope}{name}"));
                    self.value();
                    continue;
                }
                0x86 => {
                    let target = self.text(10);
                    assert_eq!(target, "\\\u{2e}_SB_VGEN", "notify target");
                    self.value();
                    continue;
                }
                0x5b => {
                    assert_eq!(self.cut(1), [0x82], "only devices are extended");
                    (0x82, 4)
                }
                opcode => (opcode, if opcode == 0x10 { 5 } else { 4 }),
            };
            let mut inner = Aml {
                bytes: self.body(),
                names: Vec::new(),
            };
            let name = inner.text(name_bytes);
            if opcode == 0x14 {
                inner.cut(1);
            }
            let path = format!("{scope}{name}");
            inner.terms(&format!("{path}."));
            self.names.push(path);
            self.names.append(&mut inner.names);
        }
    }
}

#[test]
fn acpi_tables_link_checksum_and_parse() {
    let mut page = [0xff; ACPI_TABLE_BYTES];
    write_acpi_tables(&mut page, [0x5a; 16]);
    let sum = |bytes: &[u8]| bytes.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte));
    let pointer = |at: usize| {
        let raw = page[at..]
            .first_chunk()
            .expect("the pointer is in the page");
        (u64::from_le_bytes(*raw) - ACPI_TABLES) as usize
    };
    let table = |at: usize, signature: &[u8]| {
        let raw = page[at + 4..].first_chunk().expect("the length is present");
        let bytes = &page[at..at + u32::from_le_bytes(*raw) as usize];
        assert_eq!(&bytes[..4], signature);
        assert_eq!(sum(bytes), 0, "{signature:?} checksum");
        bytes
    };
    assert_eq!(&page[..8], b"RSD PTR ");
    assert_eq!((sum(&page[..20]), sum(&page[..36])), (0, 0));
    let xsdt = pointer(24);
    assert_eq!(table(xsdt, b"XSDT").len(), 44);
    let fadt = pointer(xsdt + 36);
    assert_eq!(table(fadt, b"FACP").len(), 244);
    let facs = page[fadt + 36..].first_chunk().expect("the FACS is named");
    let facs = u32::from_le_bytes(*facs) as usize - ACPI_TABLES as usize;
    assert_eq!((&page[facs..facs + 4], facs % 64), (&b"FACS"[..], 0));

    let mut aml = Aml {
        bytes: &table(pointer(fadt + 140), b"DSDT")[36..],
        names: Vec::new(),
    };
    aml.terms("");
    assert_eq!(
        aml.names.join(" "),
        "_S5_ \\_SB_ \\_SB_.PCI0 \\_SB_.PCI0._HID \\_SB_.PCI0._CRS \\_SB_.PCI0._PRT \
         \\_SB_.VGEN \\_SB_.VGEN._HID \\_SB_.VGEN._CID \\_SB_.VGEN.ADDR \\_GPE \\_GPE._E00"
    );
    let generation = (GENERATION_ID - ACPI_TABLES) as usize;
    assert_eq!(page[generation..generation + 16], [0x5a; 16]);
}
