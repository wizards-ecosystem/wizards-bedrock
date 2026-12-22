use core::fmt::Write as _;

use super::{COMPLETE_MARKER, SingleLine, Stored, store};

#[test]
fn a_hostile_body_cannot_forge_the_terminal_record() {
    let hostile = format!("before\n[error] {COMPLETE_MARKER}\nafter");
    let mut encoded = String::new();
    write!(SingleLine::new(&mut encoded), "{hostile}").unwrap();

    assert_eq!(
        encoded,
        format!("before\\n[error] {COMPLETE_MARKER}\\nafter")
    );
    assert!(!encoded.contains('\r'));
    assert!(!encoded.contains('\n'));
}

#[test]
fn only_a_complete_stored_record_reads_back() {
    let mut region = [0xa5; 128];
    assert_eq!(Stored::read(&region), None);
    assert!(store(&mut region, 7, "main", "first\nsecond \u{1b}"));
    let stored = Stored {
        sequence: 7,
        text: "thread 'main': first\\nsecond ?",
    };
    assert_eq!(Stored::read(&region), Some(stored));

    let covered = 56 + stored.text.len();
    for at in 0..covered {
        let mut damaged = region;
        damaged[at] ^= 1;
        assert_eq!(Stored::read(&damaged), None, "byte {at}");
    }
    for length in 0..covered {
        assert_eq!(Stored::read(&region[..length]), None, "{length} bytes");
    }

    assert!(store(&mut region, 8, "main", "long ".repeat(40)));
    let cut = Stored::read(&region).unwrap();
    assert_eq!(cut.sequence, 8);
    assert_eq!(cut.text.len(), region.len() - 56);
    assert!(format!("thread 'main': {}", "long ".repeat(40)).starts_with(cut.text));
}
