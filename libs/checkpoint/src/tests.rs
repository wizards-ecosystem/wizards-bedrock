use super::{CHUNKS, Commit, Error, Head, Medium, SECTORS, Sector, publish, restore};

#[derive(Clone, Copy)]
enum Effect {
    None,
    Partial,
    Full,
}

#[derive(Clone)]
struct Disk {
    stable: [Sector; SECTORS],
    visible: [Sector; SECTORS],
    calls: usize,
    failure: Option<(usize, Effect)>,
}

impl Disk {
    fn new() -> Self {
        Self {
            stable: [[0; 512]; SECTORS],
            visible: [[0; 512]; SECTORS],
            calls: 0,
            failure: None,
        }
    }

    fn fail_at(&mut self, call: usize, effect: Effect) {
        self.calls = 0;
        self.failure = Some((call, effect));
    }

    fn fault(&mut self) -> Option<Effect> {
        self.calls += 1;
        self.failure
            .filter(|&(call, _)| call == self.calls)
            .map(|(_, effect)| effect)
    }

    fn cut(&mut self) {
        self.visible = self.stable;
        self.failure = None;
    }

    fn clear_failure(&mut self) {
        self.failure = None;
    }
}

impl Medium for Disk {
    fn read(&mut self, sector: u8) -> Result<Sector, Error> {
        Ok(self.visible[usize::from(sector)])
    }

    fn write(&mut self, sector: u8, data: &Sector) -> Result<(), Error> {
        let fault = self.fault();
        let destination = &mut self.visible[usize::from(sector)];
        match fault {
            None | Some(Effect::Full) => *destination = *data,
            Some(Effect::Partial) => destination[..256].copy_from_slice(&data[..256]),
            Some(Effect::None) => {}
        }
        if matches!(fault, Some(Effect::Partial | Effect::Full)) {
            self.stable[usize::from(sector)] = self.visible[usize::from(sector)];
        }
        if fault.is_some() {
            Err(Error::Io)
        } else {
            Ok(())
        }
    }

    fn flush(&mut self) -> Result<(), Error> {
        let fault = self.fault();
        match fault {
            None | Some(Effect::Full) => self.stable = self.visible,
            Some(Effect::Partial) => {
                for sector in 0..SECTORS {
                    if sector % 2 == 0 {
                        self.stable[sector] = self.visible[sector];
                    }
                }
            }
            Some(Effect::None) => {}
        }
        if fault.is_some() {
            Err(Error::Io)
        } else {
            Ok(())
        }
    }
}

fn chunks(seed: u8) -> [Sector; CHUNKS] {
    core::array::from_fn(|i| [seed.wrapping_add(i as u8); 512])
}

fn restored(disk: &mut Disk) -> Result<Option<(Head, [Sector; CHUNKS])>, Error> {
    let mut output = [[0; 512]; CHUNKS];
    restore(disk, &mut output).map(|head| head.map(|(head, _)| (head, output)))
}

#[test]
fn interrupted_publication_and_replay() {
    let first = chunks(1);
    let second = chunks(31);
    let third = chunks(61);
    let mut disk = Disk::new();
    let first_head = match publish(&mut disk, None, &first).unwrap() {
        Commit::Published { head, written } => {
            assert_eq!(usize::from(written), CHUNKS);
            head
        }
        Commit::Replayed(_) => panic!("first publication was replayed"),
    };
    let second_head = match publish(&mut disk, Some(first_head), &second).unwrap() {
        Commit::Published { head, written } => {
            assert_eq!(usize::from(written), CHUNKS);
            head
        }
        Commit::Replayed(_) => panic!("second publication was replayed"),
    };
    let baseline = disk.clone();
    let published = publish(&mut disk, Some(second_head), &third).unwrap();
    let third_head = match published {
        Commit::Published { head, written } => {
            assert_eq!(usize::from(written), CHUNKS);
            head
        }
        Commit::Replayed(_) => panic!("third publication was replayed"),
    };
    let calls = disk.calls - baseline.calls;
    assert_eq!(calls, CHUNKS + 4);
    assert_eq!(restored(&mut disk), Ok(Some((third_head, third))));
    assert_eq!(
        publish(&mut disk, Some(second_head), &third),
        Ok(Commit::Replayed(third_head))
    );
    assert_eq!(
        publish(&mut disk, Some(first_head), &third),
        Err(Error::Conflict)
    );
    assert_eq!(
        publish(&mut disk, Some(second_head), &first),
        Err(Error::Conflict)
    );

    for call in 1..=calls {
        for effect in [Effect::None, Effect::Partial, Effect::Full] {
            for power_loss in [false, true] {
                let mut interrupted = baseline.clone();
                interrupted.fail_at(call, effect);
                assert_eq!(
                    publish(&mut interrupted, Some(second_head), &third),
                    Err(Error::Io)
                );
                if power_loss {
                    interrupted.cut();
                } else {
                    interrupted.clear_failure();
                }
                let recovered = restored(&mut interrupted).unwrap().unwrap();
                assert!(recovered == (second_head, second) || recovered == (third_head, third));
                let retry = publish(&mut interrupted, Some(second_head), &third).unwrap();
                assert!(
                    matches!(retry, Commit::Published { head, .. } | Commit::Replayed(head) if head == third_head)
                );
                interrupted.cut();
                assert_eq!(restored(&mut interrupted), Ok(Some((third_head, third))));
            }
        }
    }

    for call in 1..=calls {
        for effect in [Effect::None, Effect::Partial, Effect::Full] {
            for power_loss in [false, true] {
                let mut interrupted = Disk::new();
                interrupted.fail_at(call, effect);
                assert_eq!(publish(&mut interrupted, None, &first), Err(Error::Io));
                if power_loss {
                    interrupted.cut();
                } else {
                    interrupted.clear_failure();
                }
                match restored(&mut interrupted) {
                    Ok(None) => {
                        assert!(
                            matches!(publish(&mut interrupted, None, &first), Ok(Commit::Published { head, .. }) if head == first_head)
                        );
                    }
                    Ok(Some((head, contents))) => {
                        assert_eq!((head, contents), (first_head, first));
                        assert_eq!(
                            publish(&mut interrupted, None, &first),
                            Ok(Commit::Replayed(first_head))
                        );
                    }
                    Err(Error::Corrupt)
                        if call == CHUNKS + 3 && matches!(effect, Effect::Partial) => {}
                    result => panic!("unexpected first recovery: {result:?}"),
                }
            }
        }
    }

    let mut sparse = Disk::new();
    let [a, b, c, ..] = first;
    let zero = [0; 512];
    let Commit::Published {
        head: parent,
        written: 2,
    } = publish(&mut sparse, None, &[a, a, b, zero]).unwrap()
    else {
        panic!("duplicate or zero sectors reached disk")
    };
    let moved = [b, b, a, zero, c];
    let Commit::Published { head, written: 1 } =
        publish(&mut sparse, Some(parent), &moved).unwrap()
    else {
        panic!("reordering rewrote unchanged data")
    };
    sparse.cut();
    let mut output = [[0; 512]; 5];
    assert_eq!(
        restore(&mut sparse, &mut output),
        Ok(Some((head, moved.len())))
    );
    assert_eq!(output, moved);

    let mut damaged = disk.clone();
    let root = (third_head.revision % 2) as usize;
    damaged.visible[root][100] ^= 1;
    damaged.stable = damaged.visible;
    assert_ne!(restored(&mut damaged), Ok(Some((third_head, third))));
    let mut damaged = disk;
    let slot = usize::from(damaged.visible[root][super::SLOTS]);
    damaged.visible[slot][0] ^= 1;
    damaged.stable = damaged.visible;
    assert_eq!(restored(&mut damaged), Err(Error::Corrupt));
}
