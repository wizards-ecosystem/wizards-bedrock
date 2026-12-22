pub(crate) const NANOSECONDS: u64 = 1_000_000_000;

pub(crate) const fn ticks(nanoseconds: u64, hertz: u32) -> u64 {
    let hertz = hertz as u64;
    nanoseconds / NANOSECONDS * hertz + nanoseconds % NANOSECONDS * hertz / NANOSECONDS
}

pub(crate) const fn nanoseconds_until(ticks: u64, hertz: u32) -> u64 {
    let hertz = hertz as u64;
    (ticks / hertz)
        .saturating_mul(NANOSECONDS)
        .saturating_add((ticks % hertz * NANOSECONDS).div_ceil(hertz))
}
