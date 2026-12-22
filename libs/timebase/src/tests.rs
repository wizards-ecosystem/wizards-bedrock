use super::*;

#[test]
fn a_conversion_is_exact_and_survives_publication() {
    let elapsed = Timebase::nanoseconds(2_500_000_000).unwrap();
    assert_eq!(elapsed.convert(2_500_000_000), 1_000_000_000);
    for ns in [0, 1, 7, 999_999_999, 86_400_000_000_123] {
        let ticks = elapsed.invert(ns);
        assert!(elapsed.convert(ticks) >= ns);
        assert!(ticks == 0 || elapsed.convert(ticks - 1) < ns);
    }
    assert_eq!(elapsed.elapsed(100, 99), 0);
    assert_eq!(elapsed.elapsed(100, 2_500_000_100), 1_000_000_000);

    let countdown = Timebase::ticks(1_000_000_000).unwrap();
    assert_eq!(countdown.convert(3_000_000), 3_000_000);

    assert_eq!(Timebase::from_bits(elapsed.to_bits()), elapsed);
}

#[test]
fn concurrent_readings_do_not_go_back_or_escape_revocation() {
    let clock = Clock::new();
    std::thread::scope(|scope| {
        for offset in 0..4_u64 {
            let clock = &clock;
            scope.spawn(move || {
                let mut previous = 0;
                for value in 0..10_000_u64 {
                    let observed = clock.observe(value * 4 + offset);
                    assert!(observed >= previous);
                    previous = observed;
                }
            });
        }
    });
    assert_eq!(clock.observe(1), 39_999);
    assert!(clock.revoke());
    assert_eq!(clock.revoked_at(), Some(39_999));
    assert_eq!(clock.observe(u64::MAX), 39_999);
    assert!(!clock.revoke());

    let racing = Clock::new();
    std::thread::scope(|scope| {
        for offset in 0..4_u64 {
            let clock = &racing;
            scope.spawn(move || {
                let mut previous = 0;
                for value in 0..10_000_u64 {
                    let observed = clock.observe(value * 4 + offset);
                    assert!(observed >= previous);
                    previous = observed;
                }
            });
        }
        scope.spawn(|| {
            racing.revoke();
        });
    });
    let frozen = racing.revoked_at().unwrap();
    assert_eq!(racing.observe(u64::MAX), frozen);
}
