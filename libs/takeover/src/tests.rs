use core::mem::take;

use crate::wire::{CHUNK_BYTES, Fault, MESSAGE_BYTES, Malformed, Message, Part, Secret};
use crate::{Acknowledgement, Arbiter, Ask, Grant, Identity, Member, Pairing, Role};

const RECORD: usize = 8;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut word = self.0;
        word = (word ^ word >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        word = (word ^ word >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        word ^ word >> 31
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    fn identity(&mut self) -> Identity {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.next().to_le_bytes());
        bytes[8..].copy_from_slice(&self.next().to_le_bytes());
        Identity(bytes)
    }
}

struct Machine {
    me: Identity,
    member: Member,
    log: Vec<u8>,
    // The log positions that frames not yet out depend on.
    frames: Vec<u64>,
}

impl Machine {
    fn new(me: Identity) -> Self {
        Self {
            me,
            member: Member::new(me),
            log: Vec::new(),
            frames: Vec::new(),
        }
    }
}

#[derive(Clone)]
enum Sent {
    Ask([u8; 32]),
    Grant([u8; 32]),
    Link(Vec<u8>),
}

#[derive(Default, Debug)]
struct Seen {
    frames: u32,
    kept_by_primary: u32,
    taken_by_standby: u32,
    refused_primary: u32,
    refused_standby: u32,
    dropped_follower: u32,
}

struct Run {
    random: Random,
    arbiter: Arbiter,
    machines: Vec<Machine>,
    network: Vec<Sent>,
    // The longest log that anything that left depends on.
    released: Vec<u8>,
    holders: Vec<Identity>,
    seen: Seen,
}

impl Run {
    fn new(seed: u64) -> Self {
        let mut random = Random(seed);
        let machines = (0..3).map(|_| Machine::new(random.identity())).collect();
        Self {
            random,
            arbiter: Arbiter::default(),
            machines,
            network: Vec::new(),
            released: Vec::new(),
            holders: Vec::new(),
            seen: Seen::default(),
        }
    }

    // A message is lost, arrives once or arrives twice.
    fn send(&mut self, sent: &Sent) {
        for _ in 0..[0, 1, 1, 1, 2][self.random.below(5)] {
            self.network.push(sent.clone());
        }
    }

    fn send_link(&mut self, message: Message<'_>) {
        let mut bytes = vec![0; MESSAGE_BYTES];
        let length = message.encode(&mut bytes).expect("a valid message");
        bytes.truncate(length);
        self.send(&Sent::Link(bytes));
    }

    fn step(&mut self) {
        if !self.network.is_empty() && self.random.below(100) < 55 {
            let at = match self.random.below(2) {
                0 => 0,
                _ => self.random.below(self.network.len()),
            };
            let sent = self.network.remove(at);
            let to = self.random.below(self.machines.len());
            self.deliver(&sent, to);
        } else {
            let of = self.random.below(self.machines.len());
            self.act(of);
        }
    }

    fn deliver(&mut self, sent: &Sent, to: usize) {
        match sent {
            Sent::Ask(bytes) => {
                let ask = Ask::decode(bytes).expect("an ask");
                if let Some(grant) = self.arbiter.ask(ask) {
                    self.send(&Sent::Grant(grant.encode()));
                }
            }
            Sent::Grant(bytes) => self.learn(to, Grant::decode(bytes).expect("a grant")),
            Sent::Link(bytes) => {
                let (message, rest) = Message::prefix(bytes).expect("a link message");
                assert!(rest.is_empty(), "a message is longer than its sender said");
                self.receive(to, message);
            }
        }
    }

    fn receive(&mut self, to: usize, message: Message<'_>) {
        let machine = &mut self.machines[to];
        let member = &mut machine.member;
        let _ = match message {
            Message::Alive(grant) => return self.learn(to, grant),
            Message::Acknowledgement(message) => member.acknowledged(message),
            Message::Pairing(message) => member.follow(message),
            Message::Snapshot(part) => {
                let is_first = matches!(member.role(), Role::Joining { held: None, .. });
                if is_first && member.hold(part.term, part.position) {
                    machine.log = part.bytes.0.to_vec();
                }
                return;
            }
            Message::Log {
                term,
                position,
                bytes,
            } => {
                let start = position as usize;
                let end = start + bytes.0.len();
                if member.acknowledgement().is_some()
                    && (start..end).contains(&machine.log.len())
                    && member.hold(term, end as u64)
                {
                    machine.log.truncate(start);
                    machine.log.extend_from_slice(bytes.0);
                }
                return;
            }
            Message::Hello(_) | Message::Digest { .. } => return,
        };
    }

    fn learn(&mut self, to: usize, grant: Grant) {
        let machine = &mut self.machines[to];
        let before = machine.member.role();
        machine.member.learn(grant);
        let after = machine.member.role();
        match after {
            Role::Alone { term, .. } if after != before => {
                assert_eq!(
                    self.holders.len() as u64 + 1,
                    term,
                    "a term has two holders or was passed over"
                );
                self.holders.push(machine.me);
                assert!(
                    machine.log.starts_with(&self.released),
                    "the holder of term {term} lacks what left a machine"
                );
                match before {
                    Role::Paired { .. } => self.seen.kept_by_primary += 1,
                    Role::Following { .. } => self.seen.taken_by_standby += 1,
                    _ => {}
                }
            }
            Role::Idle { .. } => {
                machine.log.clear();
                machine.frames.clear();
                match before {
                    Role::Paired { .. } => self.seen.refused_primary += 1,
                    Role::Following { claims: true, .. } => self.seen.refused_standby += 1,
                    Role::Following { .. } => self.seen.dropped_follower += 1,
                    _ => {}
                }
            }
            _ => {}
        }
        // Not always, so that a machine without a world hears late grants too.
        if self.random.below(2) == 0 {
            let _ = machine.member.join(grant);
        }
    }

    fn act(&mut self, of: usize) {
        let choice = self.random.below(1000);
        if choice < 3 {
            self.machines[of] = Machine::new(self.random.identity());
            return;
        }
        let member = &self.machines[of].member;
        if member.grant().is_some() {
            return self.serve(of, choice);
        }
        if choice < 60 {
            let _ = self.machines[of].member.claim();
        } else if let Some(message) = member.acknowledgement()
            && choice < 750
        {
            self.send_link(Message::Acknowledgement(message));
        } else {
            let ask = member.ask();
            self.send(&Sent::Ask(ask.encode()));
        }
    }

    fn serve(&mut self, of: usize, choice: usize) {
        let term = self.holders.len() as u64;
        match choice {
            0..120 => {
                let record = self.random.next().to_le_bytes();
                let machine = &mut self.machines[of];
                machine.log.extend_from_slice(&record);
                machine.frames.push(machine.log.len() as u64);
            }
            120..450 => self.let_frames_out(of),
            450..550 => {
                let grant = self.machines[of].member.grant().expect("a primary");
                self.send_link(Message::Alive(grant));
            }
            550..820 => {
                let log = self.machines[of].log.clone();
                let grant = self.machines[of].member.grant().expect("a primary");
                let cut = self.random.below(log.len() / RECORD + 1) * RECORD;
                if cut != 0 && choice < 650 {
                    self.send_link(Message::Snapshot(Part {
                        term: grant.term,
                        snapshot: [1; 16],
                        base: None,
                        digest: [2; 32],
                        position: cut as u64,
                        total: cut as u64,
                        offset: 0,
                        bytes: Secret(&log[..cut]),
                    }));
                } else if cut != log.len() {
                    let length = (self.random.below(9) + 1) * RECORD;
                    self.send_link(Message::Log {
                        term: grant.term,
                        position: cut as u64,
                        bytes: Secret(&log[cut..log.len().min(cut + length)]),
                    });
                }
            }
            820..900 => {
                let other = self.random.below(self.machines.len());
                let standby = &self.machines[other];
                if matches!(standby.member.role(), Role::Joining { term: of_term, .. } if of_term == term)
                {
                    let standby = standby.me;
                    let _ = self.machines[of].member.pair(standby);
                }
            }
            900..960 => {
                if let Some(message) = self.machines[of].member.pairing() {
                    self.send_link(Message::Pairing(message));
                }
            }
            _ => {
                let _ = self.machines[of].member.claim();
                let ask = self.machines[of].member.ask();
                self.send(&Sent::Ask(ask.encode()));
            }
        }
    }

    fn let_frames_out(&mut self, of: usize) {
        for position in take(&mut self.machines[of].frames) {
            let machine = &mut self.machines[of];
            if self.random.below(10) < 3 || !machine.member.release(position) {
                machine.frames.push(position);
                continue;
            }
            let depends = &machine.log[..position as usize];
            if self.released.len() < depends.len() {
                assert!(
                    depends.starts_with(&self.released),
                    "frames of two histories left"
                );
                self.released = depends.to_vec();
            } else {
                assert!(
                    self.released.starts_with(depends),
                    "frames of two histories left"
                );
            }
            self.seen.frames += 1;
        }
    }
}

#[test]
fn what_left_any_machine_is_in_the_log_of_the_next_holder() {
    let mut total = Seen::default();
    for seed in 0..2000 {
        let mut run = Run::new(seed);
        for _ in 0..2500 {
            run.step();
        }
        total.frames += run.seen.frames;
        total.kept_by_primary += run.seen.kept_by_primary;
        total.taken_by_standby += run.seen.taken_by_standby;
        total.refused_primary += run.seen.refused_primary;
        total.refused_standby += run.seen.refused_standby;
        total.dropped_follower += run.seen.dropped_follower;
    }
    println!("{total:?}");
    assert!(
        total.frames > 10_000
            && total.kept_by_primary > 100
            && total.taken_by_standby > 100
            && total.refused_primary > 50
            && total.refused_standby > 50
            && total.dropped_follower > 50,
        "the runs reached too little: {total:?}"
    );
}

#[test]
fn late_messages_of_a_lost_term_change_nothing() {
    let mut random = Random(2);
    let [first, second, third] = [(); 3].map(|()| random.identity());
    let granted = |term, holder| Grant { term, holder };

    let mut primary = Member::new(first);
    primary.learn(granted(1, first));
    let mut standby = Member::new(second);
    standby.learn(granted(1, first));
    assert!(standby.join(granted(1, first)) && standby.hold(1, 100));
    let late = standby.acknowledgement().expect("a base is held");
    assert!(primary.pair(second) && primary.claim());

    primary.learn(granted(2, first));
    standby.learn(granted(2, first));
    assert!(standby.join(granted(2, first)) && standby.hold(2, 40));
    assert!(primary.pair(second));
    let _ = primary.acknowledged(late);
    let _ = standby.hold(1, 100);
    let held = standby.acknowledgement().expect("a base is held");
    assert!(primary.acknowledged(held));
    assert!(!primary.release(50), "an earlier copy vouched for this one");
    assert!(primary.release(40));

    let pairing = primary.pairing().expect("a pair");
    assert!(standby.follow(pairing) && standby.claim());
    standby.learn(granted(3, second));
    assert!(standby.release(60) && standby.pair(third));
    standby.learn(granted(4, third));
    let _ = standby.join(granted(2, first));
    let _ = standby.hold(2, 40);
    let _ = standby.follow(pairing);
    standby.learn(granted(3, second));
    assert!(!standby.release(60), "an old grant was taken twice");
}

#[test]
fn a_message_has_one_form_and_any_other_is_refused() {
    let mut random = Random(1);
    let identity = random.identity();
    let grant = Grant {
        term: 0x0102_0304_0506_0708,
        holder: identity,
    };
    let ask = Ask {
        term: 0,
        asker: identity,
    };
    assert_eq!(Ask::decode(&ask.encode()), Ok(ask));
    assert_eq!(Grant::decode(&grant.encode()), Ok(grant));
    assert_eq!(Ask::decode(&grant.encode()), Err(Malformed));
    assert_eq!(Grant::decode(&ask.encode()), Err(Malformed));
    assert_eq!(Grant::decode(&grant.encode()[..31]), Err(Malformed));
    for at in 0..grant.encode().len() {
        let mut other = grant.encode();
        other[at] ^= 0x80;
        if let Ok(accepted) = Grant::decode(&other) {
            assert_ne!(accepted, grant, "byte {at} is ignored");
            assert_eq!(accepted.encode(), other);
        }
    }

    let term = 0x1112_1314_1516_1718;
    let part = Part {
        term,
        snapshot: random.identity().0,
        base: Some(random.identity().0),
        digest: core::array::from_fn(|at| at as u8),
        position: 0x2122_2324_2526_2728,
        total: 1003,
        offset: 1000,
        bytes: Secret(&[1, 2, 3]),
    };
    let messages = [
        Message::Hello(identity),
        Message::Alive(grant),
        Message::Snapshot(part),
        Message::Log {
            term,
            position: 0x3132_3334_3536_3738,
            bytes: Secret(&[4, 5]),
        },
        Message::Acknowledgement(Acknowledgement {
            term,
            standby: identity,
            held: 0x4142_4344_4546_4748,
        }),
        Message::Pairing(Pairing {
            term,
            standby: identity,
            floor: 0x5152_5354_5556_5758,
        }),
        Message::Digest {
            term,
            position: 0x6162_6364_6566_6768,
            digest: [7; 32],
        },
    ];
    for message in messages {
        let mut bytes = [0xee; 128];
        let length = message.encode(&mut bytes).expect("room for the message");
        assert_eq!(
            Message::prefix(&bytes),
            Ok((message, &bytes[length..])),
            "{message:?}"
        );
        for end in 0..length {
            assert_eq!(Message::prefix(&bytes[..end]), Err(Fault::Short), "{end}");
            assert_eq!(message.encode(&mut [0; 128][..end]), None, "{end}");
        }
        for at in 0..length {
            let mut other = bytes;
            other[at] ^= 0x80;
            if let Ok((accepted, _)) = Message::prefix(&other) {
                assert_ne!(accepted, message, "byte {at} of {message:?} is ignored");
                let mut again = [0xee; 128];
                accepted.encode(&mut again).expect("room for the message");
                assert_eq!(again, other, "byte {at} of {message:?}");
            }
        }
    }

    let long = vec![0; CHUNK_BYTES + 1];
    let mut out = vec![0; 2 * MESSAGE_BYTES];
    for refused in [
        Part {
            snapshot: [0; 16],
            ..part
        },
        Part {
            base: Some([0; 16]),
            ..part
        },
        Part {
            offset: 1001,
            ..part
        },
        Part {
            offset: u64::MAX,
            total: u64::MAX,
            ..part
        },
        Part {
            bytes: Secret(&[]),
            ..part
        },
        Part {
            total: u64::MAX,
            bytes: Secret(&long),
            ..part
        },
    ] {
        assert_eq!(
            Message::Snapshot(refused).encode(&mut out),
            None,
            "{refused:?}"
        );
    }
    let longest = Message::Snapshot(Part {
        total: u64::MAX,
        bytes: Secret(&long[1..]),
        ..part
    });
    assert_eq!(longest.encode(&mut out), Some(MESSAGE_BYTES));
}
