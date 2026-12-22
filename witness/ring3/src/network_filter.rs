use ebpf_form::{EbpfError, translate};
use extension_form::{
    Assembler, FormError, Hook, Instruction, Operation, Register, RegisterType, Width, ingress,
};
use native_abi::ring::{Opcode, Submission, flags};
use native_abi::{PAGE_BYTES, Rights};
use net_core::wire::ipv4::Ipv4Address;
use witness_rt::{Data, IngressFilter, Refused, Ring, SharedMemory};

use crate::boot_program::{Failure, Session};
use crate::ebpf::{EXIT, Slot, jump_if_equal, set, slot};
use crate::network_link;
use crate::network_setup::TENANTS;
use crate::packet::{read_packet, send_packet};

// The object the supervisor's world owns and shares with the driver: a slot for each tenant.
const VERSION: u32 = 1;
const SLOT_BYTES: usize = 1024;
const STATE_AT: usize = 0;
const REFUSED_AT: usize = 4;
const LENGTH_AT: usize = 8;
const PROGRAM_AT: usize = 16;
const PROGRAM_BYTES: usize = SLOT_BYTES - PROGRAM_AT;
const BYTES: usize = TENANTS * SLOT_BYTES;
const PAGES: u32 = BYTES.div_ceil(PAGE_BYTES) as u32;

// What the driver made of the program in a slot.
const RUNNING: u32 = 1;
const UNFIT: u32 = 2;

const ETHERTYPE_AT: u32 = 12;
const ARP: u64 = 0x0806;
const IPV4: u64 = 0x0800;
const VERSION_AND_LENGTH_AT: u32 = 14;
const WITHOUT_OPTIONS: u64 = 0x45;
const FRAGMENT_AT: u32 = 20;
const FRAGMENT: u64 = 0x3fff;
const PROTOCOL_AT: u32 = 23;
const ICMP: u64 = 1;
const TCP: u64 = 6;
const DESTINATION_AT: u32 = 30;
const ICMP_TYPE_AT: u32 = 34;
const ECHO_REQUEST: u64 = 0x0800;
const TCP_PORT_AT: u32 = 36;

#[derive(Clone, Copy)]
pub(super) struct Program {
    bytes: [u8; PROGRAM_BYTES],
    length: usize,
}

// What a tenant's filter is written in. Both say the same.
#[derive(Clone, Copy)]
pub(super) enum Source {
    Form,
    Ebpf,
}

// Passes ARP, and what is for `address` if it is an echo request or TCP to a port of the range.
// Drops the rest, with every fragment and every header that has options.
pub(super) const fn services(
    source: Source,
    address: Ipv4Address,
    first_port: u16,
    last_port: u16,
) -> Option<Program> {
    match source {
        Source::Form => match in_form(address, first_port, last_port) {
            Ok(program) => Some(program),
            Err(_) => None,
        },
        Source::Ebpf => match in_ebpf(address, first_port, last_port) {
            Ok(program) => Some(program),
            Err(_) => None,
        },
    }
}

const fn in_form(
    address: Ipv4Address,
    first_port: u16,
    last_port: u16,
) -> Result<Program, FormError> {
    let mut bytes = [0; PROGRAM_BYTES];
    let mut assembler = Assembler::new(&mut bytes, Hook::Ingress);
    let start = assembler.register(RegisterType::Word);
    assembler.constant(start, 0);
    let mut writer = Writer {
        start,
        value: assembler.register(RegisterType::Word),
        other: assembler.register(RegisterType::Word),
        flag: assembler.register(RegisterType::Flag),
        assembler,
    };
    writer.load(ETHERTYPE_AT, Width::Two);
    writer.equal(ARP);
    writer.decide_if(ingress::PASS);
    writer.require(IPV4);
    writer.load(VERSION_AND_LENGTH_AT, Width::One);
    writer.require(WITHOUT_OPTIONS);
    writer.load(FRAGMENT_AT, Width::Two);
    writer.assembler.constant(writer.other, FRAGMENT);
    writer.binary(Operation::And, writer.value, writer.value, writer.other);
    writer.require(0);
    writer.load(DESTINATION_AT, Width::Four);
    writer.require(address.to_bits() as u64);
    writer.load(PROTOCOL_AT, Width::One);
    writer.equal(TCP);
    writer.push(Instruction::If {
        condition: writer.flag,
    });
    writer.load(TCP_PORT_AT, Width::Two);
    writer.assembler.constant(writer.other, first_port as u64);
    writer.binary(Operation::Less, writer.flag, writer.value, writer.other);
    writer.decide_if(ingress::DROP);
    writer.assembler.constant(writer.other, last_port as u64);
    writer.binary(Operation::Less, writer.flag, writer.other, writer.value);
    writer.decide_if(ingress::DROP);
    writer.decide(ingress::PASS);
    writer.push(Instruction::EndIf);
    writer.require(ICMP);
    writer.load(ICMP_TYPE_AT, Width::Two);
    writer.require(ECHO_REQUEST);
    writer.decide(ingress::PASS);
    match writer.assembler.finish() {
        Ok(length) => Ok(Program { bytes, length }),
        Err(error) => Err(error),
    }
}

mod opcode {
    pub(super) const JUMP: u8 = 0x05;
    pub(super) const LOAD_CONSTANT: u8 = 0x18;
    pub(super) const LOAD_FRAME_WORD: u8 = 0x20;
    pub(super) const LOAD_FRAME_HALF: u8 = 0x28;
    pub(super) const LOAD_FRAME_BYTE: u8 = 0x30;
    pub(super) const JUMP_IF_GREATER: u8 = 0x25;
    pub(super) const JUMP_IF_SHARED_BITS: u8 = 0x45;
    pub(super) const JUMP_IF_NOT_EQUAL: u8 = 0x55;
    pub(super) const JUMP_IF_NOT_EQUAL_REGISTER: u8 = 0x5d;
    pub(super) const JUMP_IF_LESS: u8 = 0xa5;
    pub(super) const MOVE_REGISTER: u8 = 0xbf;
}

const fn in_ebpf(
    address: Ipv4Address,
    first_port: u16,
    last_port: u16,
) -> Result<Program, EbpfError> {
    const TO_TCP: usize = 18;
    const TO_PASS: usize = 21;
    const TO_DROP: usize = 23;
    const fn load(code: u8, offset: u32) -> Slot {
        slot(code, 0, 0, 0, offset as i32)
    }
    const fn distance(at: usize, target: usize) -> i16 {
        (target - at - 1) as i16
    }
    const fn drop_if(code: u8, value: u64, at: usize) -> Slot {
        slot(code, 0, 0, distance(at, TO_DROP), value as i32)
    }
    let program: [Slot; 25] = [
        slot(opcode::MOVE_REGISTER, 6, 1, 0, 0),
        load(opcode::LOAD_FRAME_HALF, ETHERTYPE_AT),
        jump_if_equal(0, ARP as u32, distance(2, TO_PASS)),
        drop_if(opcode::JUMP_IF_NOT_EQUAL, IPV4, 3),
        load(opcode::LOAD_FRAME_BYTE, VERSION_AND_LENGTH_AT),
        drop_if(opcode::JUMP_IF_NOT_EQUAL, WITHOUT_OPTIONS, 5),
        load(opcode::LOAD_FRAME_HALF, FRAGMENT_AT),
        drop_if(opcode::JUMP_IF_SHARED_BITS, FRAGMENT, 7),
        load(opcode::LOAD_FRAME_WORD, DESTINATION_AT),
        slot(opcode::LOAD_CONSTANT, 1, 0, 0, address.to_bits() as i32),
        [0; 8],
        slot(
            opcode::JUMP_IF_NOT_EQUAL_REGISTER,
            0,
            1,
            distance(11, TO_DROP),
            0,
        ),
        load(opcode::LOAD_FRAME_BYTE, PROTOCOL_AT),
        jump_if_equal(0, TCP as u32, distance(13, TO_TCP)),
        drop_if(opcode::JUMP_IF_NOT_EQUAL, ICMP, 14),
        load(opcode::LOAD_FRAME_HALF, ICMP_TYPE_AT),
        jump_if_equal(0, ECHO_REQUEST as u32, distance(16, TO_PASS)),
        slot(opcode::JUMP, 0, 0, distance(17, TO_DROP), 0),
        load(opcode::LOAD_FRAME_HALF, TCP_PORT_AT),
        drop_if(opcode::JUMP_IF_LESS, first_port as u64, 19),
        drop_if(opcode::JUMP_IF_GREATER, last_port as u64, 20),
        set(0, ingress::PASS),
        EXIT,
        set(0, ingress::DROP),
        EXIT,
    ];
    let mut bytes = [0; PROGRAM_BYTES];
    match translate(program.as_flattened(), Hook::Ingress, &mut bytes) {
        Ok(length) => Ok(Program { bytes, length }),
        Err(error) => Err(error),
    }
}

struct Writer<'a> {
    assembler: Assembler<'a>,
    start: Register,
    value: Register,
    other: Register,
    flag: Register,
}

impl Writer<'_> {
    const fn push(&mut self, instruction: Instruction) {
        self.assembler.push(instruction);
    }

    const fn binary(
        &mut self,
        operation: Operation,
        to: Register,
        left: Register,
        right: Register,
    ) {
        self.push(Instruction::Binary {
            operation,
            to,
            left,
            right,
        });
    }

    const fn load(&mut self, offset: u32, width: Width) {
        self.push(Instruction::Load {
            to: self.value,
            base: self.start,
            offset,
            width,
        });
    }

    const fn equal(&mut self, value: u64) {
        self.assembler.constant(self.other, value);
        self.binary(Operation::Equal, self.flag, self.value, self.other);
    }

    const fn decide(&mut self, verdict: u32) {
        self.push(Instruction::DecideConstant { verdict });
    }

    const fn decide_if(&mut self, verdict: u32) {
        self.push(Instruction::If {
            condition: self.flag,
        });
        self.decide(verdict);
        self.push(Instruction::EndIf);
    }

    const fn require(&mut self, value: u64) {
        self.equal(value);
        self.push(Instruction::If {
            condition: self.flag,
        });
        self.push(Instruction::Else);
        self.decide(ingress::DROP);
        self.push(Instruction::EndIf);
    }
}

// The supervisor's side of the object.
pub(super) struct Offered(SharedMemory);

impl Offered {
    // Gives the driver every program and, if there is one, the quota for their code.
    pub(super) fn send<const N: usize>(
        session: &mut Session,
        data: &mut Data,
        driver: u64,
        programs: &[Option<Program>; N],
        quota: u64,
    ) -> Result<Self, Failure> {
        const { assert!(N <= TENANTS, "a program without a slot") };
        let memory = session
            .submit(Submission {
                second: 1,
                flags: flags::SHAREABLE,
                ..Submission::simple(Opcode::MemoryCreate, 0, PAGES.into())
            })?
            .value;
        // Past the link, which a sender may have too.
        let base = network_link::END;
        session.map(0, memory, base, PAGES, flags::MAP_WRITE)?;
        let mut slots = SharedMemory::mapped(base, BYTES).ok_or(Failure::Child)?;
        for (tenant, program) in programs.iter().enumerate() {
            if let Some(Program { bytes, length }) = program {
                slots.write(at(tenant, PROGRAM_AT), &bytes[..*length]);
                slots.store(at(tenant, LENGTH_AT), *length as u32);
            }
        }
        let shared = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
        let version = VERSION.to_le_bytes();
        send_packet(session, data, driver, &version, &[(memory, shared)])?;
        if programs.iter().any(Option::is_some) {
            send_packet(session, data, driver, &[], &[(quota, Rights::MODIFY)])?;
        }
        Ok(Self(slots))
    }

    // Whether the driver refused the tenant's program, which it has said once the stack runs.
    pub(super) fn is_unfit(&self, tenant: usize) -> bool {
        self.0.load(at(tenant, STATE_AT)) == UNFIT
    }

    // The frames the tenant's filter has refused, modulo 2^32, if it has one.
    pub(super) fn refused(&self, tenant: usize) -> Option<u32> {
        (self.0.load(at(tenant, STATE_AT)) == RUNNING).then(|| self.0.load(at(tenant, REFUSED_AT)))
    }
}

enum Gate {
    Open,
    Filtered { filter: IngressFilter, refused: u32 },
    Closed,
}

// The driver's side: what stands before each tenant's ring.
pub(super) struct Filters {
    slots: SharedMemory,
    gates: [Gate; TENANTS],
}

impl Filters {
    // Nothing may be pending on the ring at `ring`.
    pub(super) fn receive(ring: u64, data: &mut Data, from: u64) -> Result<Self, Failure> {
        let mut session = Session::over(Ring::mapped(ring));
        let (version, [memory]) = read_packet(&mut session, data, from)?;
        if u32::from_le_bytes(version) != VERSION {
            return Err(Failure::Child);
        }
        session.map(0, memory, network_link::END, PAGES, flags::MAP_WRITE)?;
        session.simple(Opcode::Close, memory)?;
        let mut filters = Self {
            slots: SharedMemory::mapped(network_link::END, BYTES).ok_or(Failure::Child)?,
            gates: [const { Gate::Open }; TENANTS],
        };
        let lengths: [usize; TENANTS] =
            core::array::from_fn(|tenant| filters.slots.load(at(tenant, LENGTH_AT)) as usize);
        if lengths == [0; TENANTS] {
            return Ok(filters);
        }
        let ([], [quota]) = read_packet(&mut session, data, from)?;
        let mut blinds = [[0; 4]; TENANTS];
        let bytes = blinds.as_flattened_mut();
        let draw = Submission::simple(Opcode::Random, 0, 0).bytes(0, 0, bytes.len() as u32);
        if session.submit(draw)?.value != bytes.len() as u64 {
            return Err(Failure::Child);
        }
        data.read(0, bytes);
        let mut ring = Ring::mapped(ring);
        for (tenant, (length, blind)) in lengths.into_iter().zip(blinds).enumerate() {
            if length != 0 {
                filters.load(&mut ring, quota, tenant, length, u32::from_ne_bytes(blind))?;
            }
        }
        Session::over(ring).simple(Opcode::Close, quota)?;
        Ok(filters)
    }

    fn load(
        &mut self,
        ring: &mut Ring,
        quota: u64,
        tenant: usize,
        length: usize,
        blind: u32,
    ) -> Result<(), Failure> {
        let mut bytes = [0; PROGRAM_BYTES];
        let loaded = match bytes.get_mut(..length) {
            Some(program) => {
                self.slots.read(at(tenant, PROGRAM_AT), program);
                IngressFilter::load(ring, quota, tenant as u32, program, blind)
            }
            None => Err(Refused::Program),
        };
        let (gate, state) = match loaded {
            Ok(filter) => (Gate::Filtered { filter, refused: 0 }, RUNNING),
            Err(Refused::Program) => (Gate::Closed, UNFIT),
            Err(Refused::Kernel) => return Err(Failure::Child),
        };
        self.gates[tenant] = gate;
        self.slots.store(at(tenant, STATE_AT), state);
        Ok(())
    }

    // `frame` must be the driver's own copy, which nothing changes between this and the ring.
    pub(super) fn pass(&mut self, tenant: usize, frame: &[u8]) -> bool {
        match &mut self.gates[tenant] {
            Gate::Open => true,
            Gate::Closed => false,
            Gate::Filtered { filter, refused } => {
                let passes = filter.passes(frame);
                if !passes {
                    *refused = refused.wrapping_add(1);
                    self.slots.store(at(tenant, REFUSED_AT), *refused);
                }
                passes
            }
        }
    }
}

const fn at(tenant: usize, field: usize) -> usize {
    tenant * SLOT_BYTES + field
}
