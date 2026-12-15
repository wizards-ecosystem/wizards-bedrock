use core::arch::asm;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU64, Ordering};

use super::{cpu, interrupt, percpu, xstate};

static CAPABLE: AtomicU64 = AtomicU64::new(0);

pub(super) fn register() {
    assert!(
        !interrupt::are_enabled(),
        "CPU registration requires a stable processor"
    );
    if cpu::supports_sha256() {
        CAPABLE.fetch_or(1u64 << percpu::processor(), Ordering::Release);
    }
}

pub fn accelerator() -> Option<bedrock_sha256::Accelerator> {
    (percpu::covers_frozen_areas(CAPABLE.load(Ordering::Acquire))
        && xstate::user_state_is_isolated())
    .then_some(compress)
}

fn compress(state: &mut [u32; 8], blocks: &[[u8; 64]], constants: &[u32; 64]) {
    if blocks.is_empty() {
        return;
    }
    assert!(
        xstate::user_state_is_isolated(),
        "SHA requires live SSE state"
    );
    let order: [u8; 16] = [3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12];
    let mut saved = MaybeUninit::<[u8; 176]>::uninit();
    // SAFETY: all possible processors support SHA, SSSE3 and SSE4.1 and preserve SSE on
    // switches. The loop reads one whole block and 64 constants per iteration. Its unaligned
    // stores fit the state and spill area, and it restores every XMM register it uses.
    unsafe {
        asm!(
            r#"
            movdqu [{saved}+0], xmm0
            movdqu [{saved}+16], xmm1
            movdqu [{saved}+32], xmm2
            movdqu [{saved}+48], xmm3
            movdqu [{saved}+64], xmm4
            movdqu [{saved}+80], xmm5
            movdqu [{saved}+96], xmm6
            movdqu [{saved}+112], xmm7
            movdqu [{saved}+128], xmm8
            movdqu [{saved}+144], xmm9
            movdqu [{saved}+160], xmm10
            movdqu xmm10, [{order}]
            movdqu xmm3, [{state}]
            movdqu xmm2, [{state}+16]
            pshufd xmm1, xmm3, 0xb1
            pshufd xmm2, xmm2, 0x1b
            movdqa xmm3, xmm1
            palignr xmm1, xmm2, 8
            pblendw xmm2, xmm3, 0xf0
            .macro rounds msg
            movdqu xmm0, [{k}]
            paddd xmm0, \msg
            sha256rnds2 xmm2, xmm1, xmm0
            pshufd xmm0, xmm0, 0x0e
            sha256rnds2 xmm1, xmm2, xmm0
            add {k}, 16
            .endm
            .macro extend a, b, c, d
            sha256msg1 \a, \b
            movdqa xmm7, \d
            palignr xmm7, \c, 4
            paddd \a, xmm7
            sha256msg2 \a, \d
            rounds \a
            .endm
            2:
            movdqa xmm8, xmm1
            movdqa xmm9, xmm2
            movdqu xmm3, [{data}]
            movdqu xmm4, [{data}+16]
            movdqu xmm5, [{data}+32]
            movdqu xmm6, [{data}+48]
            pshufb xmm3, xmm10
            pshufb xmm4, xmm10
            pshufb xmm5, xmm10
            pshufb xmm6, xmm10
            rounds xmm3
            rounds xmm4
            rounds xmm5
            rounds xmm6
            .rept 3
            extend xmm3, xmm4, xmm5, xmm6
            extend xmm4, xmm5, xmm6, xmm3
            extend xmm5, xmm6, xmm3, xmm4
            extend xmm6, xmm3, xmm4, xmm5
            .endr
            .purgem extend
            .purgem rounds
            paddd xmm1, xmm8
            paddd xmm2, xmm9
            sub {k}, 256
            add {data}, 64
            dec {count}
            jnz 2b
            pshufd xmm3, xmm1, 0x1b
            pshufd xmm2, xmm2, 0xb1
            movdqa xmm1, xmm3
            pblendw xmm1, xmm2, 0xf0
            palignr xmm2, xmm3, 8
            movdqu [{state}], xmm1
            movdqu [{state}+16], xmm2
            movdqu xmm0, [{saved}+0]
            movdqu xmm1, [{saved}+16]
            movdqu xmm2, [{saved}+32]
            movdqu xmm3, [{saved}+48]
            movdqu xmm4, [{saved}+64]
            movdqu xmm5, [{saved}+80]
            movdqu xmm6, [{saved}+96]
            movdqu xmm7, [{saved}+112]
            movdqu xmm8, [{saved}+128]
            movdqu xmm9, [{saved}+144]
            movdqu xmm10, [{saved}+160]
            "#,
            saved = in(reg) saved.as_mut_ptr(),
            order = in(reg) order.as_ptr(),
            state = in(reg) state.as_mut_ptr(),
            data = inout(reg) blocks.as_ptr() => _,
            count = inout(reg) blocks.len() => _,
            k = inout(reg) constants.as_ptr() => _,
            options(nostack),
        );
    }
}
