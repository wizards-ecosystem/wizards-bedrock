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
