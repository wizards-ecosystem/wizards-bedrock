use core::mem::ManuallyDrop;
use core::ops::Deref;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering, fence};

use super::direct_pointer;
use super::pool::{ArenaFrame, FrameKind};

const FRAME_BYTES: u64 = frame_space::FRAME_SIZE;

struct Home<T> {
    holders: AtomicUsize,
    value: T,
    page: ManuallyDrop<ArenaFrame>,
}

// A shared value in an arena object frame that holds itself; the last holder drops both.
pub(crate) struct Counted<T>(NonNull<Home<T>>);

// SAFETY: the home is reached only through shared references, and the last holder may drop the
// value on another processor, so both bounds are needed.
unsafe impl<T: Send + Sync> Send for Counted<T> {}
// SAFETY: as for `Send`.
unsafe impl<T: Send + Sync> Sync for Counted<T> {}

impl<T> Counted<T> {
    const FITS: () = assert!(
        size_of::<Home<T>>() <= FRAME_BYTES as usize && align_of::<Home<T>>() <= 64,
        "a counted value and its home fit one frame"
    );

    pub(crate) fn new(value: T, page: ArenaFrame) -> Self {
        let () = Self::FITS;
        assert!(
            page.kind() == FrameKind::ArenaObject,
            "a counted value opened over a {:?} frame",
            page.kind()
        );
        let Some(home) = direct_pointer(page.address(), FRAME_BYTES)
            .and_then(|base| NonNull::new(base.cast::<Home<T>>()))
        else {
            panic!("a counted value lost its direct-map address");
        };
        // SAFETY: the page is a fresh object frame this token alone names, page aligned and large
        // enough, and nothing reads it before this write; the token moves into its own bytes.
        unsafe {
            home.write(Home {
                holders: AtomicUsize::new(1),
                value,
                page: ManuallyDrop::new(page),
            });
        };
        Self(home)
    }

    fn home(&self) -> &Home<T> {
        // SAFETY: this holder keeps the count above zero, so the home stays written and in place.
        unsafe { self.0.as_ref() }
    }
}

impl<T> Clone for Counted<T> {
    fn clone(&self) -> Self {
        let before = self.home().holders.fetch_add(1, Ordering::Relaxed);
        assert!(
            before < usize::MAX / 2,
            "a counted value ran out of holders"
        );
        Self(self.0)
    }
}

impl<T> Deref for Counted<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.home().value
    }
}

impl<T> Drop for Counted<T> {
    fn drop(&mut self) {
        if self.home().holders.fetch_sub(1, Ordering::Release) != 1 {
            return;
        }
        fence(Ordering::Acquire);
        // SAFETY: this was the last holder, so no other reference to the home remains, and this
        // read moves it out once; the home's own frame is then dropped last.
        let Home { value, page, .. } = unsafe { self.0.as_ptr().read() };
        drop(value);
        drop(ManuallyDrop::into_inner(page));
    }
}
