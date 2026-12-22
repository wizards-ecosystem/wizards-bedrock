#[cfg(verus_only)]
use vstd::arithmetic::div_mod::*;
#[cfg(verus_only)]
use vstd::arithmetic::mul::*;
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

// Host steps at world time zero: negative when a restored world is older than this boot.
#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Epoch(pub i64);

verus! {

spec fn grid(steps: int, precision: u64) -> int {
    let most = u64::MAX as int / precision as int;
    (if steps < 0 { 0 } else if steps > most { most } else { steps }) * precision
}

pub closed spec fn reading(epoch: Epoch, host: u64, precision: u64) -> int {
    grid(host as int / precision as int - epoch.0, precision)
}

proof fn lemma_grid(a: int, b: int, precision: u64)
    requires
        precision > 0,
        a <= b,
    ensures
        0 <= grid(a, precision) <= grid(b, precision) <= u64::MAX,
        grid(a, precision) % (precision as int) == 0,
{
    let p = precision as int;
    let most = u64::MAX as int / p;
    let x = grid(a, precision) / p;
    let clamp = |s: int| if s < 0 { 0 } else if s > most { most } else { s };
    lemma_div_pos_is_pos(u64::MAX as int, p);
    lemma_fundamental_div_mod(u64::MAX as int, p);
    lemma_mul_is_commutative(most, p);
    lemma_mul_inequality(0, clamp(a), p);
    lemma_mul_inequality(clamp(a), clamp(b), p);
    lemma_mul_inequality(clamp(b), most, p);
    lemma_mod_multiples_basic(clamp(a), p);
}

pub proof fn lemma_reading_is_monotone(epoch: Epoch, earlier: u64, later: u64, precision: u64)
    requires
        precision > 0,
        earlier <= later,
    ensures
        reading(epoch, earlier, precision) <= reading(epoch, later, precision),
{
    lemma_div_is_ordered(earlier as int, later as int, precision as int);
    lemma_grid(
        earlier as int / precision as int - epoch.0,
        later as int / precision as int - epoch.0,
        precision,
    );
}

proof fn lemma_due(epoch: Epoch, world: u64, steps: int, precision: u64)
    requires
        precision > 0,
        steps == world as int / precision as int + if world % precision == 0 { 0int } else { 1int },
    ensures
        ({
            let most = u64::MAX as int / precision as int;
            let r = grid(steps + epoch.0, precision);
            let fits = steps <= most && steps + epoch.0 <= most;
            &&& fits ==> reading(epoch, r as u64, precision) >= world
            &&& world > 0 ==> forall|host: u64| !fits || host < r ==>
                #[trigger] reading(epoch, host, precision) < world
        }),
{
    let p = precision as int;
    let most = u64::MAX as int / p;
    let first = steps + epoch.0;
    let r = grid(first, precision);
    let fits = steps <= most && first <= most;
    lemma_fundamental_div_mod(world as int, p);
    lemma_mod_bound(world as int, p);
    lemma_div_pos_is_pos(world as int, p);
    lemma_div_pos_is_pos(u64::MAX as int, p);
    lemma_mul_is_commutative(world as int / p, p);
    lemma_mul_is_distributive_sub_other_way(p, steps, 1);
    lemma_mul_is_distributive_add_other_way(p, world as int / p, 1);
    assert((steps - 1) * p < world <= steps * p);
    lemma_grid(first, first, precision);
    if fits {
        if first >= 0 {
            lemma_div_multiples_vanish(first, p);
            lemma_mul_is_commutative(first, p);
            assert(r / p == first);
        } else {
            lemma_basic_div(0, p);
            lemma_mul_inequality(steps, if -epoch.0 > most { most } else { -epoch.0 as int }, p);
        }
        assert(reading(epoch, r as u64, precision) >= world);
    }
    if world > 0 {
        assert(steps >= 1) by {
            if world as int / p == 0 {
                lemma_mul_basics(p);
            }
        }
        assert forall|host: u64| !fits || host < r implies
            #[trigger] reading(epoch, host, precision) < world by {
            let at = host as int / p;
            lemma_div_is_ordered(host as int, u64::MAX as int, p);
            lemma_fundamental_div_mod(host as int, p);
            lemma_mod_bound(host as int, p);
            lemma_mul_is_commutative(at, p);
            if fits && first <= at {
                lemma_mul_inequality(first, at, p);
            }
            let read = if at - epoch.0 < 0 { 0 } else if at - epoch.0 > most { most } else {
                at - epoch.0
            };
            assert(read <= steps - 1);
            lemma_mul_inequality(read, steps - 1, p);
        }
    }
}

} // verus!

#[verus_spec(r =>
    requires precision > 0,
    ensures r == grid(steps as int, precision),
)]
fn on_grid(steps: i128, precision: u64) -> u64 {
    let most = u64::MAX / precision;
    let steps = if steps < 0 {
        0
    } else if steps > i128::from(most) {
        most
    } else {
        steps as u64
    };
    proof! {
        lemma_grid(steps as int, steps as int, precision);
    }
    steps * precision
}

#[verus_verify]
impl Epoch {
    #[verus_spec(r =>
        requires
            precision > 1,
            elapsed % precision == 0,
        ensures
            reading(r, now, precision) == elapsed,
            forall|later: u64| now <= later ==> #[trigger] reading(r, later, precision) >= elapsed,
    )]
    pub fn resume(now: u64, precision: u64, elapsed: u64) -> Self {
        proof! {
            let p = precision as int;
            lemma_div_is_ordered_by_denominator(now as int, 2, p);
            lemma_div_is_ordered_by_denominator(elapsed as int, 2, p);
            lemma_div_pos_is_pos(now as int, p);
            lemma_div_pos_is_pos(elapsed as int, p);
            lemma_div_is_ordered(elapsed as int, u64::MAX as int, p);
            lemma_fundamental_div_mod(elapsed as int, p);
            lemma_mul_is_commutative(elapsed as int / p, p);
        }
        let epoch = Self((now / precision) as i64 - (elapsed / precision) as i64);
        proof! {
            assert forall|later: u64| now <= later implies
                #[trigger] reading(epoch, later, precision) >= elapsed by {
                lemma_reading_is_monotone(epoch, now, later, precision);
            }
        }
        epoch
    }

    #[verus_spec(r =>
        requires precision > 0,
        ensures
            r == reading(self, host, precision),
            r % precision == 0,
    )]
    pub fn read(self, host: u64, precision: u64) -> u64 {
        let steps = i128::from(host / precision) - i128::from(self.0);
        proof! {
            lemma_grid(steps as int, steps as int, precision);
        }
        on_grid(steps, precision)
    }

    #[verus_spec(r =>
        requires precision > 0,
        ensures
            r % precision == 0,
            forall|earlier: u64| earlier <= now ==>
                #[trigger] reading(self, earlier, precision) <= r,
            r <= reading(self, now, precision) + precision,
    )]
    pub fn captured(self, now: u64, precision: u64) -> u64 {
        let partial = !now.is_multiple_of(precision);
        let steps = i128::from(now / precision) - i128::from(self.0);
        let rounded = if partial { steps + 1 } else { steps };
        proof! {
            lemma_grid(steps as int, rounded as int, precision);
            let most = u64::MAX as int / precision as int;
            lemma_div_pos_is_pos(u64::MAX as int, precision as int);
            lemma_mul_is_distributive_add_other_way(precision as int, steps as int, 1);
            lemma_grid(rounded as int, rounded as int, precision);
            assert forall|earlier: u64| earlier <= now implies
                #[trigger] reading(self, earlier, precision) <= grid(rounded as int, precision) by {
                lemma_reading_is_monotone(self, earlier, now, precision);
            }
        }
        on_grid(rounded, precision)
    }

    #[verus_spec(r =>
        requires precision > 1,
        ensures
            world == u64::MAX ==> r == u64::MAX,
            r < u64::MAX ==> reading(self, r, precision) >= world,
            0 < world < u64::MAX ==> forall|host: u64| host < r ==>
                #[trigger] reading(self, host, precision) < world,
    )]
    pub fn due(self, world: u64, precision: u64) -> u64 {
        proof! {
            lemma_div_is_ordered_by_denominator(world as int, 2, precision as int);
            lemma_div_pos_is_pos(world as int, precision as int);
        }
        let whole = world / precision;
        let steps = if world.is_multiple_of(precision) {
            whole
        } else {
            whole + 1
        };
        let most = u64::MAX / precision;
        let host = i128::from(steps) + i128::from(self.0);
        proof! {
            lemma_due(self, world, steps as int, precision);
        }
        if world == u64::MAX || steps > most || host > i128::from(most) {
            return u64::MAX;
        }
        on_grid(host, precision)
    }
}
