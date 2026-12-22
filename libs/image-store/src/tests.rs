use std::collections::BTreeMap;

use bedrock_sha256::digest;

use store_publication::index::{self, Key};

use super::{BLOCK_BYTES, Block, Digest, Error, Hashed, Medium, ReadOnly, Store};
use crate::root::Root;

const OWNER: [u8; 32] = [17; 32];
const NEXT: [u8; 32] = [29; 32];

#[derive(Clone, Copy, Debug)]
enum Failure {
    Lose,
    Tear,
    Complete,
}

#[derive(Clone, Debug)]
struct Disk {
    blocks: u64,
    durable: BTreeMap<u64, Box<Block>>,
    pending: BTreeMap<u64, Box<Block>>,
    fault: Option<(usize, Failure)>,
    mutations: usize,
    reads: usize,
    former_owner: Option<[u8; 32]>,
}

impl Disk {
    fn new(blocks: u64) -> Self {
        Self {
            blocks,
            durable: BTreeMap::new(),
            pending: BTreeMap::new(),
            fault: None,
            mutations: 0,
            reads: 0,
            former_owner: None,
        }
    }

    fn target(&mut self) -> Option<Failure> {
        self.mutations += 1;
        self.fault
            .filter(|&(at, _)| at == self.mutations)
            .map(|(_, failure)| failure)
    }

    fn crash(&mut self) {
        self.pending.clear();
        self.fault = None;
    }
}

impl Medium for Disk {
    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, block: u64, into: &mut Block) -> Result<(), Error> {
        assert!(block < self.blocks, "read escaped the leased extent");
        self.reads += 1;
        if let Some(data) = self
            .pending
            .get(&block)
            .or_else(|| self.durable.get(&block))
        {
            into.copy_from_slice(data.as_ref());
        } else {
            into.fill(0);
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &Block) -> Result<(), Error> {
        assert!(block < self.blocks, "write escaped the leased extent");
        if block >= 2
            && let Some(owner) = self.former_owner
        {
            for peer in [0, 1] {
                let mut fallback = self.clone();
                fallback.crash();
                fallback.durable.remove(&peer);
                assert!(
                    Store::open(&mut fallback, owner).is_err(),
                    "storage reused while a former root could recover"
                );
            }
        }
        match self.target() {
            None => {
                self.pending.insert(block, Box::new(*data));
                Ok(())
            }
            Some(failure) => {
                match failure {
                    Failure::Lose => {}
                    Failure::Tear => {
                        let found = self
                            .durable
                            .entry(block)
                            .or_insert_with(|| Box::new([0; BLOCK_BYTES]));
                        found[..512].copy_from_slice(&data[..512]);
                    }
                    Failure::Complete => {
                        self.durable.insert(block, Box::new(*data));
                    }
                }
                Err(Error::Io)
            }
        }
    }

    fn flush(&mut self) -> Result<(), Error> {
        match self.target() {
            Some(Failure::Lose) => Err(Error::Io),
            Some(Failure::Tear) => {
                if let Some((block, data)) = self.pending.pop_last() {
                    self.durable.insert(block, data);
                }
                Err(Error::Io)
            }
            Some(Failure::Complete) => {
                self.durable.append(&mut self.pending);
                Err(Error::Io)
            }
            None => {
                self.durable.append(&mut self.pending);
                Ok(())
            }
        }
    }
}

fn verify(store: &mut Store<'_, Disk>, address: Digest, bytes: &[u8]) -> Result<(), Error> {
    assert_eq!(store.len(address)?, bytes.len() as u64);
    let mut output = vec![0xa5; bytes.len() + 9];
    assert_eq!(store.read(address, 0, &mut output)?, bytes.len());
    assert_eq!(&output[..bytes.len()], bytes);
    assert_eq!(&output[bytes.len()..], &[0xa5; 9]);
    let mut received = 0;
    store.read_into(address, bytes.len() as u64, |offset, chunk| {
        assert_eq!(offset, received as u64);
        assert_eq!(chunk, &bytes[received..received + chunk.len()]);
        received += chunk.len();
        Ok(())
    })?;
    assert_eq!(received, bytes.len());
    Ok(())
}

fn exercise_failures() -> Result<(), Error> {
    let original = [37; BLOCK_BYTES];
    let mut updated = vec![37; 4 * BLOCK_BYTES + 7];
    updated[BLOCK_BYTES..2 * BLOCK_BYTES].fill(0);
    updated[2 * BLOCK_BYTES..3 * BLOCK_BYTES].fill(19);
    let old = digest(&original);
    let new = digest(&updated);
    let mut stable = Disk::new(128);
    assert!(matches!(
        Store::open(&mut stable, OWNER),
        Err(Error::Unclaimed)
    ));
    let mut initial = Store::claim(&mut stable, OWNER)?;
    assert_eq!(initial.publish(&original)?.digest, old);

    let mut run = stable.clone();
    let mut store = Store::open(&mut run, OWNER)?;
    let before = store.medium.mutations;
    let publication = store.publish(&updated)?;
    let steps = store.medium.mutations - before;
    assert_eq!(publication.digest, new);
    assert_eq!(publication.chunks_reused, 2);
    assert_eq!(publication.chunks_written, 2);
    for step in 1..=steps {
        for failure in [Failure::Lose, Failure::Tear, Failure::Complete] {
            let mut interrupted = stable.clone();
            {
                let mut store = Store::open(&mut interrupted, OWNER)?;
                store.medium.fault = Some((store.medium.mutations + step, failure));
                assert_eq!(store.publish(&updated), Err(Error::Io));
            }
            interrupted.crash();
            let mut reopened = Store::open(&mut interrupted, OWNER)?;
            verify(&mut reopened, old, &original)?;
            match verify(&mut reopened, new, &updated) {
                Ok(()) | Err(Error::NotFound) => {}
                Err(error) => return Err(error),
            }
            assert_eq!(reopened.publish(&updated)?.digest, new);
            verify(&mut reopened, new, &updated)?;
        }
    }

    let mut same_process = stable.clone();
    let mut store = Store::open(&mut same_process, OWNER)?;
    store.medium.fault = Some((store.medium.mutations + steps, Failure::Lose));
    assert_eq!(store.publish(&updated), Err(Error::Io));
    assert_eq!(store.publish(&updated)?.chunks_written, 0);
    verify(&mut store, new, &updated)?;

    let mut blank = Disk::new(32);
    blank.fault = Some((3, Failure::Tear));
    assert!(matches!(Store::claim(&mut blank, OWNER), Err(Error::Io)));
    blank.crash();
    assert!(matches!(
        Store::claim(&mut blank, NEXT),
        Err(Error::Corrupt)
    ));
    Store::claim(&mut blank, OWNER)?;
    let mut suffix = blank.clone();
    suffix.durable.get_mut(&1).ok_or(Error::Io)?[..BLOCK_BYTES - 512].fill(0);
    assert!(matches!(
        Store::claim(&mut suffix, NEXT),
        Err(Error::Corrupt)
    ));
    Store::claim(&mut suffix, OWNER)?;
    let mut damaged = run.clone();
    damaged.durable.remove(&0);
    damaged.durable.get_mut(&1).ok_or(Error::Io)?[32] ^= 1;
    let bytes = damaged.durable.clone();
    assert!(matches!(
        Store::claim(&mut damaged, OWNER),
        Err(Error::Corrupt)
    ));
    assert_eq!(damaged.durable, bytes);
    assert!(damaged.pending.is_empty());
    blank.blocks -= 1;
    assert!(matches!(
        Store::claim(&mut blank, OWNER),
        Err(Error::Corrupt)
    ));

    let mut small = Disk::new(5);
    let mut store = Store::claim(&mut small, OWNER)?;
    assert_eq!(store.publish(&updated), Err(Error::Capacity));
    assert_eq!(store.len(new), Err(Error::NotFound));
    assert_eq!(store.publish(&original)?.digest, old);
    verify(&mut store, old, &original)?;

    let mut store = Store::open(&mut run, OWNER)?;
    let bad = digest(b"an image never supplied");
    let wrong = store.publish_from(9, bad, |_, into| {
        into.fill(55);
        Ok(())
    });
    assert_eq!(wrong, Err(Error::DigestMismatch));
    assert_eq!(store.len(bad), Err(Error::NotFound));
    let corrupt = store
        .medium
        .durable
        .values_mut()
        .find(|block| block.iter().all(|&byte| byte == 37))
        .ok_or(Error::NotFound)?;
    corrupt[7] ^= 1;
    let mut output = [0xd3; 19];
    assert_eq!(store.read(old, 0, &mut output), Err(Error::Corrupt));
    assert_eq!(output, [0xd3; 19]);
    assert_eq!(
        store.read_into(old, original.len() as u64, |_, _| Err(Error::Io)),
        Err(Error::Corrupt)
    );
    assert_eq!(store.publish(&original), Err(Error::Corrupt));

    let mut success = stable.clone();
    let store = Store::open(&mut success, OWNER)?;
    let before = store.medium.mutations;
    store.reassign(NEXT)?;
    for step in 1..=success.mutations - before {
        for failure in [Failure::Lose, Failure::Tear, Failure::Complete] {
            let mut disk = stable.clone();
            let store = Store::open(&mut disk, OWNER)?;
            store.medium.fault = Some((store.medium.mutations + step, failure));
            assert!(matches!(store.reassign(NEXT), Err(Error::Io)));
            disk.crash();
            match Store::open(&mut disk, OWNER) {
                Ok(mut store) => verify(&mut store, old, &original)?,
                Err(Error::WrongOwner) => {
                    disk.former_owner = Some(OWNER);
                    let mut recovered = Store::open(&mut disk, NEXT)?;
                    assert_eq!(recovered.len(old), Err(Error::NotFound));
                    recovered.publish(&updated)?;
                    verify(&mut recovered, new, &updated)?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    let mut assigned = Store::open(&mut stable, OWNER)?.reassign(NEXT)?;
    assert_eq!(assigned.len(old), Err(Error::NotFound));
    let zeros = vec![0; BLOCK_BYTES * 4 + 7];
    let sparse = assigned.publish(&zeros)?;
    assert_eq!(sparse.chunks_written, 0);
    assert_eq!(sparse.chunks_reused, 0);
    let again = assigned.publish(&original)?;
    assert_eq!(again.chunks_written, 1);
    assert_eq!(again.chunks_reused, 0);
    verify(&mut assigned, sparse.digest, &zeros)?;
    assert!(matches!(
        Store::open(&mut stable, OWNER),
        Err(Error::WrongOwner)
    ));
    Ok(())
}

fn exercise_read_only_and_root_regression() -> Result<(), Error> {
    let mut disk = Disk::new(32);
    let first = [0x2d; BLOCK_BYTES];
    let second = [0xc4; BLOCK_BYTES];
    let mut store = Store::claim(&mut disk, OWNER)?;
    let old = store.publish(&first)?.digest;
    let new = store.publish(&second)?.digest;
    let mutations = disk.mutations;
    let view = ReadOnly::open(&mut disk, OWNER)?;
    let mut output = [0; 16];
    assert_eq!(view.read(&mut disk, old, 0, &mut output)?, output.len());
    assert_eq!(&output, &first[..output.len()]);
    assert_eq!(view.len(&mut disk, new)?, BLOCK_BYTES as u64);
    assert_eq!(disk.mutations, mutations);

    let mut scratch = [0; BLOCK_BYTES];
    let selected = Root::read(&mut disk, &mut scratch, None)?;
    let manifest = index::find(
        &mut Hashed(&mut disk),
        selected.index(),
        selected.tail(),
        Key::image(new),
        &mut scratch,
    )?
    .ok_or(Error::NotFound)?
    .reference;
    let mut damaged_index = disk.clone();
    damaged_index
        .durable
        .get_mut(&selected.index().block)
        .ok_or(Error::NotFound)?[0] ^= 1;
    assert!(matches!(
        ReadOnly::open(&mut damaged_index, OWNER),
        Err(Error::Corrupt)
    ));
    assert_eq!(damaged_index.mutations, mutations);

    let mut damaged_manifest = disk.clone();
    damaged_manifest
        .durable
        .get_mut(&manifest.block)
        .ok_or(Error::NotFound)?[0] ^= 1;
    let view = ReadOnly::open(&mut damaged_manifest, OWNER)?;
    assert_eq!(view.len(&mut damaged_manifest, new), Err(Error::Corrupt));
    assert_eq!(view.len(&mut damaged_manifest, old)?, BLOCK_BYTES as u64);
    assert_eq!(damaged_manifest.mutations, mutations);

    let root = disk.durable.get_mut(&1).ok_or(Error::Io)?;
    root[24..32].copy_from_slice(&2u64.to_le_bytes());
    root[96..136].fill(0);
    let checksum = BLOCK_BYTES - 32;
    let seal = digest(&root[..checksum]);
    root[checksum..].copy_from_slice(&seal);
    let bytes = disk.durable.clone();
    assert!(matches!(
        ReadOnly::open(&mut disk, OWNER),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        Store::claim(&mut disk, OWNER),
        Err(Error::Corrupt)
    ));
    assert_eq!(disk.durable, bytes);
    Ok(())
}

fn exercise_scale() -> Result<(), Error> {
    let mut disk = Disk::new(5_000);
    let mut initial = vec![0; 1_900 * BLOCK_BYTES + 17];
    for (index, page) in initial.chunks_mut(BLOCK_BYTES).enumerate() {
        let seed = ((index + 1) as u64).to_le_bytes();
        for lane in page.chunks_mut(seed.len()) {
            lane.copy_from_slice(&seed[..lane.len()]);
        }
    }
    let mut store = Store::claim(&mut disk, OWNER)?;
    let first = store.publish(&initial)?;
    assert_eq!(first.chunks_written, 1_901);
    assert_eq!(first.digest, digest(&initial));
    let mut updated = initial.clone();
    updated[1861 * BLOCK_BYTES + 10] ^= 0x25;
    let expected = digest(&updated);
    let second = store.publish_from(updated.len() as u64, expected, |offset, into| {
        let start = offset as usize;
        into.copy_from_slice(&updated[start..start + into.len()]);
        Ok(())
    })?;
    assert_eq!(second.chunks_reused, 1_900);
    assert_eq!(second.chunks_written, 1);
    assert!(
        store.medium.durable.len() < 2_100,
        "metadata grew per chunk update"
    );

    let mut store = Store::open(&mut disk, OWNER)?;
    for (address, image) in [(first.digest, &initial), (second.digest, &updated)] {
        let len = image.len() as u64;
        assert_eq!(
            store.read_into(address, len - 1, |_, _| Err(Error::Io)),
            Err(Error::DigestMismatch)
        );
        assert_eq!(
            store.read_into(address, len, |_, _| Err(Error::Io)),
            Err(Error::Io)
        );
        let reads = store.medium.reads;
        let mut restored = Vec::new();
        store.read_into(address, len, |offset, chunk| {
            assert_eq!(offset, restored.len() as u64);
            restored.extend_from_slice(chunk);
            Ok(())
        })?;
        assert_eq!(&restored, image);
        assert!(
            store.medium.reads - reads < 2_000,
            "manifest reread per chunk"
        );
        for at in [0, 47, 100, 102, 103, 1850, 1862, 1900] {
            let start = at * BLOCK_BYTES - usize::from(at != 0);
            let mut output = [0x88; 24];
            let reads = store.medium.reads;
            let count = store.read(address, start as u64, &mut output)?;
            assert_eq!(
                &output[..count],
                &image[start..(start + output.len()).min(image.len())]
            );
            assert!(
                store.medium.reads - reads <= 10,
                "seek scanned unrelated blocks"
            );
        }
    }

    let original = Store::open(&mut disk, OWNER)?.reassign(NEXT)?;
    assert_eq!(original.owner, NEXT);
    for root_slot in [0, 1] {
        let mut damaged = disk.clone();
        damaged.durable.get_mut(&root_slot).ok_or(Error::NotFound)?[0] ^= 1;
        assert!(matches!(
            Store::open(&mut damaged, OWNER),
            Err(Error::WrongOwner)
        ));
        let mut fresh = Store::open(&mut damaged, NEXT)?;
        assert_eq!(fresh.len(first.digest), Err(Error::NotFound));
    }
    Ok(())
}

#[test]
fn committed_images_survive_failures_and_namespace_reuse() -> Result<(), Error> {
    exercise_failures()?;
    exercise_read_only_and_root_regression()?;
    exercise_scale()
}
