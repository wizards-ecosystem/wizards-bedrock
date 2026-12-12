use super::*;

fn boot_sector() -> [u8; SECTOR_BYTES] {
    let mut sector = [0u8; SECTOR_BYTES];
    sector[11..13].copy_from_slice(&512u16.to_le_bytes());
    sector[13] = 8;
    sector[14..16].copy_from_slice(&32u16.to_le_bytes());
    sector[16] = 2;
    sector[32..36].copy_from_slice(&1_048_576u32.to_le_bytes());
    sector[36..40].copy_from_slice(&1_024u32.to_le_bytes());
    sector[44..48].copy_from_slice(&2u32.to_le_bytes());
    sector[510] = 0x55;
    sector[511] = 0xAA;
    sector
}

#[test]
fn impossible_volume_geometry_is_refused_before_arithmetic() {
    let mut outside = boot_sector();
    outside[32..36].copy_from_slice(&2_079u32.to_le_bytes());
    assert_eq!(Bpb::parse(&outside), Err(FatError::Malformed));

    outside[32..36].copy_from_slice(&2_080u32.to_le_bytes());
    assert_eq!(Bpb::parse(&outside), Err(FatError::Malformed));
}

#[test]
fn neither_a_reserved_link_nor_an_embedded_space_hides_anything() {
    let mut volume = image_volume(1, 4);
    set_link(&mut volume, FIRST_DATA_CLUSTER, FIRST_DATA_CLUSTER + 1);
    set_link(&mut volume, FIRST_DATA_CLUSTER + 1, FIRST_RESERVED_CLUSTER);
    let last = volume
        .bpb()
        .sector_of(FIRST_DATA_CLUSTER + 1)
        .expect("cluster 3 is on the volume") as usize;
    volume.source.sectors[last].fill(0xA5);

    let entry = Entry::for_contents(FIRST_DATA_CLUSTER, SECTOR_BYTES as u32 + 1);
    let mut buffer = [0u8; SECTOR_BYTES + 1];
    assert_eq!(
        volume.read_file(&entry, 0, &mut buffer),
        Ok(buffer.len()),
        "the hare treated the unused successor as a failed read"
    );
    assert_eq!(buffer[SECTOR_BYTES], 0xA5);

    let root = volume
        .bpb()
        .sector_of(FIRST_DATA_CLUSTER)
        .expect("cluster 2 is on the volume") as usize;
    let slot = &mut volume.source.sectors[root][..ENTRY_BYTES];
    slot[..11].copy_from_slice(b"A B     TXT");
    slot[11] = attribute::ARCHIVE;
    slot[26..28].copy_from_slice(&3u16.to_le_bytes());
    let found = volume
        .lookup(FIRST_DATA_CLUSTER, b"a b.txt")
        .expect("an embedded space is a legal 8.3 name");
    assert_eq!((found.name(), found.cluster), (&b"A B.TXT"[..], 3));
}

#[test]
fn an_unreadable_speculative_link_does_not_fail_a_shorter_read() {
    struct FailedTable(SectorImage);
    impl Sectors for FailedTable {
        type Error = ();

        fn read_sector(
            &mut self,
            sector: u64,
            into: &mut [u8; SECTOR_BYTES],
        ) -> Result<(), Self::Error> {
            if sector == 2 {
                return Err(());
            }
            self.0.read_sector(sector, into)
        }
    }

    let mut sectors = vec![[0; SECTOR_BYTES]; 140];
    sectors[1][8..12].copy_from_slice(&130u32.to_le_bytes());
    sectors[131].fill(0xA5);
    let mut volume = Volume {
        source: FailedTable(SectorImage {
            sectors,
            reads: Vec::new(),
            read_limit: 32,
        }),
        base: 0,
        bpb: Bpb {
            sectors_per_cluster: 1,
            reserved_sectors: 1,
            fats: 1,
            sectors_per_fat: 2,
            active_fat: 0,
            root_cluster: 2,
            total_sectors: 140,
        },
    };
    let entry = Entry::for_contents(2, 1025);
    let mut bytes = [0; 1025];
    assert_eq!(volume.read_file(&entry, 0, &mut bytes[..513]), Ok(513));
    assert_eq!(bytes[512], 0xA5);
    assert_eq!(
        volume.read_file(&entry, 0, &mut bytes),
        Err(FatError::Unreadable)
    );

    volume.source.0.sectors[3].fill(0xE5);
    volume.source.0.sectors[131].fill(0xE5);
    let slot = &mut volume.source.0.sectors[131][..ENTRY_BYTES];
    slot.fill(0);
    slot[..11].copy_from_slice(b"TARGET  TXT");
    slot[11] = attribute::ARCHIVE;
    assert!(volume.lookup(2, b"target.txt").is_ok());
    assert_eq!(volume.lookup(2, b"missing.txt"), Err(FatError::Unreadable));
}

#[test]
fn lookup_resumes_across_directory_sectors() {
    let mut volume = image_volume(1, 4);
    set_link(&mut volume, FIRST_DATA_CLUSTER, FIRST_DATA_CLUSTER + 1);
    set_link(&mut volume, FIRST_DATA_CLUSTER + 1, END_OF_CHAIN);
    let first = volume
        .bpb()
        .sector_of(FIRST_DATA_CLUSTER)
        .expect("first cluster") as usize;
    let second = volume
        .bpb()
        .sector_of(FIRST_DATA_CLUSTER + 1)
        .expect("second cluster") as usize;
    for slot in volume.source.sectors[first].chunks_exact_mut(ENTRY_BYTES) {
        slot[0] = 0xE5;
    }
    let slot = &mut volume.source.sectors[second][..ENTRY_BYTES];
    slot[..11].copy_from_slice(b"TARGET  TXT");
    slot[11] = attribute::ARCHIVE;
    slot[26..28].copy_from_slice(&3u16.to_le_bytes());

    let mut cursor = DirectoryCursor::new(FIRST_DATA_CLUSTER);
    assert_eq!(volume.lookup_step(&mut cursor, b"target.txt"), Ok(None));
    assert_eq!(volume.source.reads.len(), 1);
    let entry = volume
        .lookup_step(&mut cursor, b"target.txt")
        .expect("second sector")
        .expect("entry");
    assert_eq!((entry.name(), entry.cluster), (&b"TARGET.TXT"[..], 3));
}

#[derive(Debug)]
struct SectorImage {
    sectors: Vec<[u8; SECTOR_BYTES]>,
    reads: Vec<u64>,
    read_limit: usize,
}

impl Sectors for SectorImage {
    type Error = ();

    fn read_sector(
        &mut self,
        sector: u64,
        into: &mut [u8; SECTOR_BYTES],
    ) -> Result<(), Self::Error> {
        self.reads.push(sector);
        if self.reads.len() > self.read_limit {
            return Err(());
        }
        let index = usize::try_from(sector).map_err(|_| ())?;
        *into = *self.sectors.get(index).ok_or(())?;
        Ok(())
    }
}

fn image_volume(sectors_per_cluster: u32, clusters: u32) -> Volume<SectorImage> {
    let total_sectors = 2 + sectors_per_cluster * clusters;
    Volume {
        source: SectorImage {
            sectors: vec![[0; SECTOR_BYTES]; total_sectors as usize],
            reads: Vec::new(),
            read_limit: 32,
        },
        base: 0,
        bpb: Bpb {
            sectors_per_cluster,
            reserved_sectors: 1,
            fats: 1,
            sectors_per_fat: 1,
            active_fat: 0,
            root_cluster: FIRST_DATA_CLUSTER,
            total_sectors,
        },
    }
}

fn set_link(volume: &mut Volume<SectorImage>, cluster: u32, next: u32) {
    let offset = cluster as usize * size_of::<u32>();
    volume.source.sectors[1][offset..offset + 4].copy_from_slice(&next.to_le_bytes());
}

fn directory_entries<S: Sectors>(
    volume: &mut Volume<S>,
    cluster: u32,
) -> Result<Vec<Entry>, FatError> {
    let mut cursor = DirectoryCursor::new(cluster);
    let mut entries = Vec::new();
    loop {
        let chunk = volume.directory_chunk(&mut cursor)?;
        entries.extend_from_slice(chunk.entries());
        if cursor.is_done() {
            return Ok(entries);
        }
    }
}

#[test]
fn a_huge_acyclic_directory_stops_at_the_entry_cap() {
    let bpb = Bpb {
        sectors_per_cluster: 32,
        reserved_sectors: 1,
        fats: 1,
        sectors_per_fat: 64,
        active_fat: 0,
        root_cluster: FIRST_DATA_CLUSTER,
        total_sectors: 100_000,
    };
    let cap = bpb.directory_cluster_limit();
    assert_eq!(cap, 128, "512 entries per cluster caps 65,536 at 128");
    assert!(bpb.clusters() > cap);
    let mut volume = Volume {
        source: CountedLine(0),
        base: 0,
        bpb,
    };
    let mut cursor = DirectoryCursor::new(FIRST_DATA_CLUSTER);

    let mut chunks = 0u32;
    let error = loop {
        match volume.directory_chunk(&mut cursor) {
            Ok(_) => {
                chunks += 1;
                assert!(chunks < cap * 40, "the walk ran past the entry cap");
            }
            Err(error) => break error,
        }
    };
    assert_eq!(error, FatError::Unbounded);
    assert_eq!(cursor.visited, cap - 1);
}

#[derive(Debug)]
struct CountedCycle {
    reads: u32,
    ceiling: u32,
}

impl Sectors for CountedCycle {
    type Error = ();

    fn read_sector(
        &mut self,
        sector: u64,
        into: &mut [u8; SECTOR_BYTES],
    ) -> Result<(), Self::Error> {
        self.reads += 1;
        if self.reads > self.ceiling {
            return Err(());
        }
        if sector == 1 {
            into.fill(0);
            into[8..12].copy_from_slice(&3u32.to_le_bytes());
            into[12..16].copy_from_slice(&2u32.to_le_bytes());
        } else {
            into.fill(0xE5);
        }
        Ok(())
    }
}

struct CountedLine(u32);

impl Sectors for CountedLine {
    type Error = ();

    fn read_sector(
        &mut self,
        sector: u64,
        into: &mut [u8; SECTOR_BYTES],
    ) -> Result<(), Self::Error> {
        self.0 += 1;
        if (1..=64).contains(&sector) {
            let base = ((sector - 1) * 128) as u32;
            for (index, slot) in into.chunks_exact_mut(4).enumerate() {
                slot.copy_from_slice(&(base + index as u32 + 1).to_le_bytes());
            }
        } else {
            into.fill(0xE5);
        }
        Ok(())
    }
}

#[test]
fn a_long_seek_yields_without_exposing_partial_output() {
    let mut volume = Volume {
        source: CountedLine(0),
        base: 0,
        bpb: Bpb {
            sectors_per_fat: 64,
            total_sectors: 8192,
            ..tiny(1)
        },
    };
    let offset = 4095 * 512 + 500;
    let mut file = FileRead::new(FIRST_DATA_CLUSTER, offset + 24, offset);
    let mut buffer = [0; 32];
    let mut turns = 0;
    loop {
        let before = volume.source.0;
        let done = volume
            .read_step(&mut file, &mut buffer)
            .expect("valid chain");
        turns += 1;
        assert!(volume.source.0 - before <= 17);
        if let Some(count) = done {
            assert_eq!(count, 24);
            break;
        }
        assert_eq!(buffer, [0; 32]);
        assert!(turns < 32);
    }
    assert!(turns > 1);
    assert_eq!(buffer[..24], [0xE5; 24]);
    assert_eq!(buffer[24..], [0; 8]);
}

fn tiny(clusters: u32) -> Bpb {
    Bpb {
        sectors_per_cluster: 1,
        reserved_sectors: 1,
        fats: 1,
        sectors_per_fat: 1,
        active_fat: 0,
        root_cluster: FIRST_DATA_CLUSTER,
        total_sectors: clusters + 2,
    }
}

#[test]
fn a_cyclic_chain_is_refused_in_both_the_directory_and_file_paths() {
    let bpb = tiny(62);
    assert_eq!(bpb.clusters(), 62);
    let ceiling = bpb.clusters() * 4;

    let mut volume = Volume {
        source: CountedCycle { reads: 0, ceiling },
        base: 0,
        bpb,
    };
    assert_eq!(
        directory_entries(&mut volume, FIRST_DATA_CLUSTER),
        Err(FatError::Unbounded),
        "the directory walk did not refuse the cyclic chain"
    );

    let mut volume = Volume {
        source: CountedCycle { reads: 0, ceiling },
        base: 0,
        bpb,
    };
    let entry = Entry::for_contents(FIRST_DATA_CLUSTER, u32::MAX);
    let mut byte = [0u8; 1];
    assert_eq!(
        volume.read_file(&entry, 2 * 512, &mut byte),
        Err(FatError::Unbounded)
    );
    assert_eq!(
        volume.read_file(&entry, u32::MAX - 1, &mut byte),
        Err(FatError::Unbounded),
        "the file skip did not refuse the cyclic chain"
    );
}
