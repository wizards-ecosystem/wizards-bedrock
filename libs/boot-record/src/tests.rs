use super::*;

#[test]
fn every_record_reads_back_and_a_malformed_one_is_refused() {
    let records = [
        Record::Verdict(Verdict {
            passed: 75,
            failed: 2,
            expected: 77,
        }),
        Record::Protections(Protections {
            write_protect: true,
            smep: false,
            smap: true,
            umip: false,
            nx: true,
        }),
        Record::Memory(Memory { colours: 64 }),
        Record::Processors(Processors { online: 2 }),
        Record::Exit(Exit { status: 7 }),
        Record::Fault(Fault {
            vector: 14,
            error: 5,
            address: 0xffff_ffff_8000_0000,
            rip: 0x40_0123,
        }),
        Record::Qualification(u128::MAX),
        Record::WorldClone(WorldClone {
            elapsed: 865_492,
            ran: 412_000,
        }),
        Record::WorldResume(7_891_245),
        Record::RecoveredPanic(RecoveredPanic {
            sequence: 3,
            bytes: 118,
        }),
    ]
    .into_iter()
    .chain(Fact::ALL.map(Record::Fact));
    for record in records {
        let line = format!("{LEVEL}{record}");
        assert_eq!(Record::parse(&line), Some(Ok(record)), "{line}");
    }

    for (body, error) in [
        ("v3 fact name=settled", Error::UnknownVersion),
        ("v01 fact name=settled", Error::Malformed),
        ("1 fact name=settled", Error::Malformed),
    ] {
        let line = format!("{LEVEL}{OPEN}{body}");
        assert_eq!(Record::parse(&line), Some(Err(error)), "{line}");
    }

    for (body, error) in [
        ("omen name=settled", Error::UnknownKind),
        ("fact name=unheard-of", Error::UnknownFact),
        ("fact", Error::Malformed),
        ("fact name=", Error::Malformed),
        ("fact title=settled", Error::Malformed),
        ("fact name=settled ", Error::Malformed),
        (" fact name=settled", Error::Malformed),
        ("verdict passed=76 failed=0", Error::Malformed),
        ("verdict failed=0 passed=76 expected=76", Error::Malformed),
        ("verdict passed=+76 failed=0 expected=76", Error::Malformed),
        ("verdict passed=076 failed=0 expected=76", Error::Malformed),
        (
            "verdict passed=76 failed=0 expected=99999999999999999999999",
            Error::Malformed,
        ),
        (
            "protections wp=1 smep=2 smap=1 umip=1 nx=1",
            Error::Malformed,
        ),
    ] {
        let line = format!("{LEVEL}{OPEN}v{VERSION} {body}");
        assert_eq!(Record::parse(&line), Some(Err(error)), "{line}");
    }

    for line in [
        "[warn ] record v4 fact name=settled",
        "[info ] recorded v1",
        "record v4",
    ] {
        assert_eq!(Record::parse(line), None, "{line}");
    }
}
