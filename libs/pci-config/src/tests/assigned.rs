use super::*;

#[test]
fn windows_are_aligned_whole_pages_inside_the_limit() {
    let memory = |size| {
        Some(Window {
            bar: Bar::Memory {
                address: 0xfebd_0000,
                wide: true,
                prefetchable: false,
            },
            size,
        })
    };
    let place = |windows| place_windows(windows, 0xe000_0000, 0x1_0000);
    let placed = place([memory(0x1000), None, memory(0x4000), None, None, None]).unwrap();
    assert_eq!(placed[0], (0xe000_0004, 0x1000));
    assert_eq!(placed[2], (0xe000_4004, 0x4000));
    for size in [0x800, 0x2_0000] {
        assert_eq!(place([memory(size), None, None, None, None, None]), None);
    }
}

#[test]
fn a_device_whose_every_message_is_taken_still_has_a_rate() {
    let mut messages = Messages::default();
    let mut admitted = |now| {
        messages.take();
        messages.admit(now)
    };
    let start = 7_000_000_000;
    assert!((0..25_000).all(|sent| admitted(start + sent)));
    assert!(!admitted(start + 25_000));
    assert!(admitted(start + 100_000_000));
}
