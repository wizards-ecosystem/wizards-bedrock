use crate::acpi::{
    CONTROL, CONTROL_BYTES, EVENT, EVENT_BYTES, GENERAL, GENERAL_BYTES, SOFT_OFF, TIMER,
    TIMER_BYTES,
};
use crate::aml::Writer;
use crate::cmos::CENTURY;
use crate::pci::INTERRUPT_LINES;
use crate::{RESET_FULL, RESET_PORT, SYSTEM_CONTROL_INTERRUPT};

pub const ACPI_TABLE_BYTES: usize = 4096;
// Linux finds the root pointer by scanning 0xe0000 to 0xfffff when the boot parameters name none.
pub const ACPI_TABLES: u64 = 0xe_0000;
pub const GENERATION_ID: u64 = ACPI_TABLES + GENERATION_OFFSET as u64;
pub const GENERATION_ID_BYTES: usize = 16;

const BASE: u32 = ACPI_TABLES as u32;
const XSDT: usize = 0x40;
const FADT: usize = 0x80;
const FACS: usize = 0x180;
const DSDT: usize = 0x1c0;
const GENERATION_OFFSET: usize = ACPI_TABLE_BYTES - GENERATION_ID_BYTES;

const HEADER_BYTES: usize = 36;
const CHECKSUM: usize = 9;
const OEM: &[u8; 6] = b"WIZARD";
const OEM_TABLE: &[u8; 8] = b"BEDROCK ";
const CREATOR: &[u8; 4] = b"WZRD";
const REVISION: u32 = 1;

pub fn write_acpi_tables(page: &mut [u8; ACPI_TABLE_BYTES], generation: [u8; GENERATION_ID_BYTES]) {
    page.fill(0);
    put(page, GENERATION_OFFSET, &generation);
    let mut aml = Writer::new(&mut page[DSDT + HEADER_BYTES..GENERATION_OFFSET]);
    write_namespace(&mut aml);
    let aml_bytes = aml.written();
    seal(page, DSDT, *b"DSDT", 2, HEADER_BYTES + aml_bytes);
    write_facs(page);
    write_fadt(page);
    put(page, XSDT + HEADER_BYTES, &address(FADT).to_le_bytes());
    seal(page, XSDT, *b"XSDT", 1, HEADER_BYTES + size_of::<u64>());
    write_root_pointer(page);
}

const fn address(offset: usize) -> u64 {
    ACPI_TABLES + offset as u64
}

fn put(page: &mut [u8], at: usize, bytes: &[u8]) {
    page[at..at + bytes.len()].copy_from_slice(bytes);
}

fn balance(page: &mut [u8], at: usize, bytes: usize, checksum: usize) {
    let sum = page[at..at + bytes]
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    page[at + checksum] = page[at + checksum].wrapping_sub(sum);
}

fn seal(page: &mut [u8], at: usize, signature: [u8; 4], revision: u8, bytes: usize) {
    put(page, at, &signature);
    put(page, at + 4, &(bytes as u32).to_le_bytes());
    put(page, at + 8, &[revision]);
    put(page, at + 10, OEM);
    put(page, at + 16, OEM_TABLE);
    put(page, at + 24, &REVISION.to_le_bytes());
    put(page, at + 28, CREATOR);
    put(page, at + 32, &REVISION.to_le_bytes());
    balance(page, at, bytes, CHECKSUM);
}

fn write_root_pointer(page: &mut [u8]) {
    const FIRST_BYTES: usize = 20;
    const BYTES: usize = 36;
    const EXTENDED_CHECKSUM: usize = 32;

    put(page, 0, b"RSD PTR ");
    put(page, 9, OEM);
    put(page, 15, &[2]);
    put(page, 20, &(BYTES as u32).to_le_bytes());
    put(page, 24, &address(XSDT).to_le_bytes());
    balance(page, 0, FIRST_BYTES, 8);
    balance(page, 0, BYTES, EXTENDED_CHECKSUM);
}

fn write_facs(page: &mut [u8]) {
    const BYTES: u32 = 64;

    put(page, FACS, b"FACS");
    put(page, FACS + 4, &BYTES.to_le_bytes());
    put(page, FACS + 32, &[2]);
}

fn write_fadt(page: &mut [u8]) {
    const BYTES: usize = 244;
    const PORT_SPACE: u8 = 1;
    const BYTE_ACCESS: u8 = 1;
    const LEGACY_DEVICES: u16 = 1;
    const NO_VGA: u16 = 1 << 2;
    const NO_MESSAGE_INTERRUPTS: u16 = 1 << 3;
    const NO_LINK_POWER: u16 = 1 << 4;
    const CACHE_FLUSH: u32 = 1;
    const HALT_STATE: u32 = 1 << 2;
    const NO_POWER_BUTTON: u32 = 1 << 4;
    const NO_SLEEP_BUTTON: u32 = 1 << 5;
    const RESET_REGISTER: u32 = 1 << 10;
    const NO_C2: u16 = 101;
    const NO_C3: u16 = 1001;

    let table = &mut page[FADT..FADT + BYTES];
    put(table, 36, &(BASE + FACS as u32).to_le_bytes());
    put(table, 40, &(BASE + DSDT as u32).to_le_bytes());
    put(
        table,
        46,
        &u16::from(SYSTEM_CONTROL_INTERRUPT).to_le_bytes(),
    );
    for (legacy, length, extended, port, bytes) in [
        (56, 88, 148, EVENT, EVENT_BYTES),
        (64, 89, 172, CONTROL, CONTROL_BYTES),
        (76, 91, 208, TIMER, TIMER_BYTES),
        (80, 92, 220, GENERAL, GENERAL_BYTES),
    ] {
        put(table, legacy, &u32::from(port).to_le_bytes());
        put(table, length, &[bytes]);
        put(table, extended, &[PORT_SPACE, bytes * 8]);
        put(table, extended + 4, &u64::from(port).to_le_bytes());
    }
    put(table, 96, &NO_C2.to_le_bytes());
    put(table, 98, &NO_C3.to_le_bytes());
    put(table, 108, &[CENTURY]);
    put(
        table,
        109,
        &(LEGACY_DEVICES | NO_VGA | NO_MESSAGE_INTERRUPTS | NO_LINK_POWER).to_le_bytes(),
    );
    put(
        table,
        112,
        &(CACHE_FLUSH | HALT_STATE | NO_POWER_BUTTON | NO_SLEEP_BUTTON | RESET_REGISTER)
            .to_le_bytes(),
    );
    put(table, 116, &[PORT_SPACE, 8, 0, BYTE_ACCESS]);
    put(table, 120, &u64::from(RESET_PORT).to_le_bytes());
    put(table, 128, &[RESET_FULL]);
    put(table, 140, &address(DSDT).to_le_bytes());
    seal(page, FADT, *b"FACP", 4, BYTES);
}

fn write_namespace(aml: &mut Writer<'_>) {
    const SCOPE: &[u8] = &[0x10];
    const DEVICE: &[u8] = &[0x5b, 0x82];
    const METHOD: &[u8] = &[0x14];
    const NOTIFY: u8 = 0x86;
    const DEVICE_SPECIFIC: u8 = 0x80;
    const DUAL_PATH: u8 = 0x2e;
    const PNP0A03: u32 = u32::from_le_bytes([0x41, 0xd0, 0x0a, 0x03]);

    aml.name(*b"_S5_");
    aml.package(4, |states| {
        for value in [SOFT_OFF, SOFT_OFF, 0, 0] {
            states.byte(value);
        }
    });
    aml.block(SCOPE, |system| {
        system.raw(b"\\_SB_");
        system.block(DEVICE, |root| {
            root.raw(b"PCI0");
            root.name(*b"_HID");
            root.dword(PNP0A03);
            root.name(*b"_CRS");
            root.buffer(&ROOT_RESOURCES);
            root.name(*b"_PRT");
            root.package(INTERRUPT_LINES.len() as u8, |routes| {
                for (slot, line) in (1u32..).zip(INTERRUPT_LINES) {
                    routes.package(4, |route| {
                        route.dword(slot << 16 | 0xffff);
                        route.byte(0);
                        route.byte(0);
                        route.byte(line);
                    });
                }
            });
        });
        system.block(DEVICE, |generation| {
            generation.raw(b"VGEN");
            generation.name(*b"_HID");
            generation.string("VMGENCTR");
            generation.name(*b"_CID");
            generation.string("VM_Gen_Counter");
            generation.name(*b"ADDR");
            generation.package(2, |address| {
                address.dword(GENERATION_ID as u32);
                address.dword((GENERATION_ID >> 32) as u32);
            });
        });
    });
    aml.block(SCOPE, |events| {
        events.raw(b"\\_GPE");
        events.block(METHOD, |method| {
            method.raw(b"_E00");
            method.raw(&[0]);
            method.raw(&[NOTIFY, b'\\', DUAL_PATH]);
            method.raw(b"_SB_VGEN");
            method.byte(DEVICE_SPECIFIC);
        });
    });
}

// Bus 0, the configuration ports, every port on either side of them, and the memory that a device
// of the guest's own may show.
const ROOT_RESOURCES: [u8; 84] = [
    0x88, 0x0d, 0x00, 2, 0x0c, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, // bus number
    0x47, 0x01, 0xf8, 0x0c, 0xf8, 0x0c, 0x01, 0x08, // 0xcf8 to 0xcff
    0x88, 0x0d, 0x00, 1, 0x0c, 3, 0, 0, 0x00, 0x00, 0xf7, 0x0c, 0, 0, 0xf8, 0x0c, //
    0x88, 0x0d, 0x00, 1, 0x0c, 3, 0, 0, 0x00, 0x0d, 0xff, 0xff, 0, 0, 0x00, 0xf3, //
    0x87, 0x17, 0x00, 0, 0x0c, 1, 0, 0, 0, 0, // uncached memory
    0x00, 0x00, 0x00, 0xe0, 0xff, 0xff, 0xff, 0xef, // 0xe0000000 to 0xefffffff
    0, 0, 0, 0, 0x00, 0x00, 0x00, 0x10, //
    0x79, 0x00,
];
