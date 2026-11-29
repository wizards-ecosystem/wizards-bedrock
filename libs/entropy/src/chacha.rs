use crate::{Secret, Wipe, set_word, word};

const SIGMA: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

fn add(state: &mut [u8], at: usize, with: usize) {
    set_word(state, at, word(state, at).wrapping_add(word(state, with)));
}

fn xor_rotate_left(state: &mut [u8], at: usize, with: usize, bits: u32) {
    set_word(
        state,
        at,
        (word(state, at) ^ word(state, with)).rotate_left(bits),
    );
}

fn quarter_round(state: &mut [u8], a: usize, b: usize, c: usize, d: usize) {
    add(state, a, b);
    xor_rotate_left(state, d, a, 16);
    add(state, c, d);
    xor_rotate_left(state, b, c, 12);
    add(state, a, b);
    xor_rotate_left(state, d, a, 8);
    add(state, c, d);
    xor_rotate_left(state, b, c, 7);
}

fn input(key: &[u8; 32], counter: u32, nonce: &[u8; 12], at: usize) -> u32 {
    match at {
        0..4 => SIGMA[at],
        4..12 => word(key, at - 4),
        12 => counter,
        _ => word(nonce, at - 13),
    }
}

// The rounds run in `out`, so no copy of the key's state outlives the caller's own wipe.
pub(crate) fn block(key: &[u8; 32], counter: u32, nonce: &[u8; 12], out: &mut [u8; 64]) {
    for at in 0..16 {
        set_word(out, at, input(key, counter, nonce, at));
    }
    for _ in 0..10 {
        quarter_round(out, 0, 4, 8, 12);
        quarter_round(out, 1, 5, 9, 13);
        quarter_round(out, 2, 6, 10, 14);
        quarter_round(out, 3, 7, 11, 15);
        quarter_round(out, 0, 5, 10, 15);
        quarter_round(out, 1, 6, 11, 12);
        quarter_round(out, 2, 7, 8, 13);
        quarter_round(out, 3, 4, 9, 14);
    }
    add_input(out, key, counter, nonce);
}

fn add_input(state: &mut [u8], key: &[u8; 32], counter: u32, nonce: &[u8; 12]) {
    for at in 0..16 {
        set_word(
            state,
            at,
            word(state, at).wrapping_add(input(key, counter, nonce, at)),
        );
    }
}

pub(crate) fn keystream(key: &[u8; 32], out: &mut [u8], wipe: Wipe) {
    let mut scratch = Secret::<64>::zero(wipe);
    let mut counter = 0u32;
    for piece in out.chunks_mut(64) {
        block(key, counter, &[0; 12], &mut scratch.bytes);
        piece.copy_from_slice(&scratch.bytes[..piece.len()]);
        counter = counter.wrapping_add(1);
    }
}
