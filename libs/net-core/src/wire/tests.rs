use super::checksum::Checksum;
use super::ethernet::{self, EtherType, MacAddress};
use super::ipv4::{self, Ipv4Address, Protocol};
use super::{arp, icmp, tcp, udp};

const ADDRESSES: ipv4::Header = ipv4::Header {
    source: Ipv4Address::new(10, 0, 0, 1),
    destination: Ipv4Address::new(10, 0, 0, 2),
    protocol: Protocol::Tcp,
};

const SEGMENT: tcp::Header = tcp::Header {
    source_port: 49152,
    destination_port: 80,
    sequence: 7,
    acknowledgment: 11,
    flags: tcp::Flags::SYN,
    window: 4096,
    urgent_pointer: 0,
    maximum_segment_size: Some(1460),
    window_scale: Some(3),
};

fn assert_every_cut_is_refused(whole: &[u8], parses: impl Fn(&[u8]) -> bool) {
    assert!(parses(whole), "the whole message parses");
    for length in 0..whole.len() {
        assert!(!parses(&whole[..length]), "cut to {length}");
    }
}

#[test]
fn a_checksum_carries_an_odd_byte_into_the_next_slice() {
    let bytes = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
    for at in 0..=bytes.len() {
        let (head, tail) = bytes.split_at(at);
        let sum = Checksum::default().add(head).add(tail).finish();
        assert_eq!(sum, 0x220d, "split at {at}");
    }
}

#[test]
fn a_cut_message_is_refused() {
    let mut out = [0; 64];

    let link = ethernet::Header {
        destination: MacAddress::BROADCAST,
        source: MacAddress([2, 0, 0, 0, 0, 1]),
        ether_type: EtherType::Arp,
    };
    let length = ethernet::emit(link, &mut out).unwrap();
    assert_every_cut_is_refused(&out[..length], |cut| ethernet::parse(cut).is_ok());

    let question = arp::Packet {
        operation: arp::Operation::Request,
        sender_hardware: link.source,
        sender_protocol: ADDRESSES.source,
        target_hardware: MacAddress([0; 6]),
        target_protocol: ADDRESSES.destination,
    };
    let length = arp::emit(question, &mut out).unwrap();
    assert_every_cut_is_refused(&out[..length], |cut| arp::parse(cut).is_ok());

    ipv4::emit(ADDRESSES, 1, 8, &mut out).unwrap();
    assert_every_cut_is_refused(&out[..28], |cut| ipv4::parse(cut).is_ok());

    let echo = icmp::Echo {
        kind: icmp::EchoKind::Request,
        identifier: 3,
        sequence: 5,
    };
    let length = icmp::emit_echo(echo, b"ping", &mut out).unwrap();
    assert_every_cut_is_refused(&out[..length], |cut| icmp::parse(cut).is_ok());

    let ports = udp::Header {
        source_port: 49152,
        destination_port: 53,
    };
    let length = udp::emit(ADDRESSES, ports, b"ping", &mut out).unwrap();
    assert_every_cut_is_refused(&out[..length], |cut| udp::parse(ADDRESSES, cut).is_ok());

    let length = tcp::emit(ADDRESSES, SEGMENT, &[b"odd", b"tail"], &mut out).unwrap();
    assert_every_cut_is_refused(&out[..length], |cut| tcp::parse(ADDRESSES, cut).is_ok());
}

#[test]
fn a_length_that_lies_is_refused_by_name() {
    let mut out = [0; 64];

    ipv4::emit(ADDRESSES, 1, 8, &mut out).unwrap();
    assert_eq!(
        ipv4::parse(&out[..27]),
        Err(ipv4::Error::TotalLength),
        "total length beyond the frame"
    );

    let length = tcp::emit(ADDRESSES, SEGMENT, &[], &mut out).unwrap();
    let segment = &mut out[..length];
    // The first option's length, then a checksum that lets the walk reach it.
    segment[21] = 0;
    segment[16..18].fill(0);
    let checksum = Checksum::pseudo_header(ADDRESSES, Protocol::Tcp, length as u16)
        .add(segment)
        .finish();
    segment[16..18].copy_from_slice(&checksum.to_be_bytes());
    assert_eq!(
        tcp::parse(ADDRESSES, segment),
        Err(tcp::Error::Option),
        "an option of length zero"
    );
}
