use core::net::{Ipv4Addr, SocketAddrV4};

use super::{Capacity, Connection, End, HalfOpen, State};
use crate::round_trip::SECOND_NS;
use crate::sequence::SequenceNumber;
use crate::wire::tcp::{Flags, Header};

const SMALL: usize = 8;
const LARGE: usize = 4096;

struct Pair {
    client: Connection,
    server: Connection,
    client_send: [u8; LARGE],
    client_receive: [u8; LARGE],
    server_receive: Vec<u8>,
}

fn connect(server_capacity: usize) -> Pair {
    let local = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 40_000);
    let remote = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 80);
    let capacity = Capacity {
        send: LARGE,
        receive: LARGE,
    };
    let client_send = [0; LARGE];
    let mut client_receive = [0; LARGE];
    let mut server_receive = vec![0; server_capacity];
    // Both sequences wrap within the test.
    let mut client = Connection::open(0, local, remote, SequenceNumber(u32::MAX - 3), capacity);
    let syn = client.transmit(0, &client_send).unwrap().unwrap().header;
    let half_open = HalfOpen {
        local: remote,
        remote: local,
        initial_send: SequenceNumber(u32::MAX),
        initial_receive: SequenceNumber(syn.sequence),
        maximum_segment_size: syn.maximum_segment_size,
        window_scale: syn.window_scale,
        answered_at: 0,
        retries: 0,
    };
    let answer = half_open.answer(server_capacity);
    client
        .receive(0, &answer, &[], &mut client_receive)
        .unwrap();
    let ack = client.transmit(0, &client_send).unwrap().unwrap().header;
    let mut server = Connection::accept(
        &half_open,
        Capacity {
            send: LARGE,
            receive: server_capacity,
        },
    );
    let reply = server.receive(0, &ack, &[], &mut server_receive).unwrap();
    assert_eq!(
        (reply, client.status().state, server.status().state),
        (None, State::Established, State::Established),
        "the handshake completes"
    );
    Pair {
        client,
        server,
        client_send,
        client_receive,
        server_receive,
    }
}

impl Pair {
    fn client_segment(&mut self, now: u64) -> Option<(Header, Vec<u8>)> {
        self.client
            .transmit(now, &self.client_send)
            .unwrap()
            .map(|segment| (segment.header, segment.payload.concat()))
    }

    fn give_server(&mut self, now: u64, (header, payload): &(Header, Vec<u8>)) -> Option<Header> {
        self.server
            .receive(now, header, payload, &mut self.server_receive)
            .unwrap()
    }

    fn give_client(&mut self, now: u64, header: &Header) -> Option<Header> {
        self.client
            .receive(now, header, &[], &mut self.client_receive)
            .unwrap()
    }
}

#[test]
fn a_fin_that_overtakes_data_takes_effect_once_the_gap_fills() {
    let mut pair = connect(LARGE);
    let data: Vec<u8> = (0..1500).map(|index| index as u8).collect();
    pair.client.write(0, &mut pair.client_send, &data).unwrap();
    pair.client.close(0);
    let first = pair.client_segment(0).unwrap();
    let second = pair.client_segment(0).unwrap();
    assert!(
        !first.0.flags.contains(Flags::FIN) && second.0.flags.contains(Flags::FIN),
        "the FIN rides on the last data"
    );

    let duplicate = pair.give_server(0, &second).unwrap();
    assert_eq!(
        (duplicate.acknowledgment, pair.server.status().readable),
        (first.0.sequence, 0),
        "the gap is reported at once"
    );
    assert_eq!(
        pair.give_server(0, &first),
        None,
        "the ACK waits for transmit"
    );
    let status = pair.server.status();
    assert_eq!(
        (status.state, status.readable, status.peer_finished),
        (State::CloseWait, data.len(), true),
        "data and FIN arrive together"
    );

    let ack = pair
        .server
        .transmit(0, &[0; LARGE])
        .unwrap()
        .unwrap()
        .header;
    assert_eq!(
        ack.acknowledgment,
        first.0.sequence.wrapping_add(data.len() as u32 + 1),
        "the FIN takes one number"
    );
    assert_eq!(
        pair.give_server(0, &second)
            .map(|again| again.acknowledgment),
        Some(ack.acknowledgment),
        "a repeated FIN is acknowledged and not counted twice"
    );
    pair.give_client(0, &ack);
    assert_eq!(
        pair.client.status().state,
        State::FinWait2,
        "our FIN is acknowledged"
    );
}

#[test]
fn an_acknowledgment_that_comes_with_a_repeated_fin_counts() {
    let mut pair = connect(LARGE);
    pair.client.close(0);
    let mut fin = pair.client_segment(0).unwrap();
    pair.give_server(0, &fin);
    let data = [7; 100];
    let mut server_send = [0; LARGE];
    pair.server.write(0, &mut server_send, &data).unwrap();
    let answer = pair.server.transmit(0, &server_send).unwrap().unwrap();
    fin.0.acknowledgment = answer.header.sequence.wrapping_add(data.len() as u32);
    pair.give_server(0, &fin);
    assert_eq!(
        (
            pair.server.status().writable,
            pair.server.transmit(2 * SECOND_NS, &server_send).unwrap()
        ),
        (LARGE, None),
        "nothing is sent again"
    );
}

#[test]
fn a_closed_window_is_probed_at_growing_intervals_for_as_long_as_the_peer_answers() {
    let mut pair = connect(SMALL);
    let data = *b"twelve bytes";
    pair.client.write(0, &mut pair.client_send, &data).unwrap();
    let mut now = 0;
    let filling = pair.client_segment(now).unwrap();
    assert_eq!(filling.1, data[..SMALL], "no byte past the window");
    pair.give_server(now, &filling);
    now = pair.server.next_deadline().unwrap();
    let full = pair
        .server
        .transmit(now, &[0; LARGE])
        .unwrap()
        .unwrap()
        .header;
    assert_eq!(full.window, 0, "the buffer is full");
    pair.give_client(now, &full);

    for _ in 0..20 {
        assert_eq!(
            pair.client_segment(now),
            None,
            "nothing to send before the deadline"
        );
        let deadline = pair.client.next_deadline().unwrap();
        assert!(deadline >= now + SECOND_NS, "the probe timer lies ahead");
        now = deadline;
        let probe = pair.client_segment(now).unwrap();
        let answer = pair.give_server(now, &probe).unwrap();
        assert_eq!(
            pair.give_client(now, &answer),
            None,
            "an answer needs no answer"
        );
    }
    assert_eq!(pair.client.status().end, None, "the peer still answers");

    let mut out = [0; SMALL];
    pair.server.read(&pair.server_receive, &mut out).unwrap();
    let update = pair
        .server
        .transmit(now, &[0; LARGE])
        .unwrap()
        .unwrap()
        .header;
    pair.give_client(now, &update);
    let rest = pair.client_segment(now).unwrap();
    assert_eq!(rest.1, data[SMALL..], "sending resumes with the next byte");
}

#[test]
fn only_a_reset_with_the_exact_number_ends_a_connection() {
    let mut pair = connect(LARGE);
    pair.client.write(0, &mut pair.client_send, b"x").unwrap();
    let (genuine, _) = pair.client_segment(0).unwrap();
    let forged = |flags, sequence: u32, acknowledgment: u32| {
        let header = Header {
            flags,
            sequence: genuine.sequence.wrapping_add(sequence),
            acknowledgment: genuine.acknowledgment.wrapping_add(acknowledgment),
            ..genuine
        };
        (header, Vec::new())
    };
    for segment in [
        forged(Flags::RST, 1, 0),
        forged(Flags::SYN, 0, 0),
        forged(Flags::ACK, 0, 1),
        forged(Flags::ACK, 0, 1 << 31),
    ] {
        assert_eq!(
            pair.give_server(0, &segment)
                .map(|answer| answer.acknowledgment),
            Some(genuine.sequence),
            "{segment:?} is challenged"
        );
        assert_eq!(pair.server.status().end, None, "{segment:?} ends nothing");
    }
    assert_eq!(
        pair.give_server(0, &forged(Flags::RST, 0, 0)),
        None,
        "a reset is not answered"
    );
    assert_eq!(
        pair.server.status().end,
        Some(End::Reset),
        "the exact number resets"
    );
}

#[test]
fn two_connections_whose_numbers_were_forged_apart_stop_answering_each_other() {
    let mut pair = connect(LARGE);
    let to_server = pair.client.acknowledge();
    let to_client = pair.server.acknowledge();
    pair.give_server(0, &(to_server, vec![0]));
    pair.client
        .receive(0, &to_client, &[0], &mut pair.client_receive)
        .unwrap();

    let mut answer = Some(pair.client.acknowledge());
    let mut answers = 0;
    while let Some(header) = answer {
        assert!(answers < 100, "the answers never end");
        answers += 1;
        answer = pair
            .give_server(0, &(header, Vec::new()))
            .and_then(|header| pair.give_client(0, &header));
    }
}
