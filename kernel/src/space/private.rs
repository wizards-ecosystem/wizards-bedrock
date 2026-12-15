use wost::arch::current::paging::{AddressSpace, Flush, FrameRef, MapError, UserAccess};
use wost::mm::pool::{self, ArenaFrame, ArenaId, Earmark, FrameKind, SealedFrame};
use x86_paging::PAGE_SIZE;

use crate::memory::Source;
use crate::thread::ThreadContext;

#[derive(Debug)]
pub(super) enum PrivatePage {
    Shared { source: Source, spare: Earmark },
    Owned(ArenaFrame),
}

impl Source {
    pub(super) fn shares_colour(&self, context: &mut ThreadContext, target: ArenaId) -> bool {
        let address = self.with_frame(context, SealedFrame::address);
        let colour = address.get() / PAGE_SIZE % u64::from(pool::colours());
        pool::usage(target).is_some_and(|usage| usage.reserved_in(colour as usize) > 0)
    }

    fn with_frame<R>(
        &self,
        context: &mut ThreadContext,
        use_frame: impl FnOnce(&SealedFrame) -> R,
    ) -> R {
        self.reach()
            .initializer(context, use_frame)
            .unwrap_or_else(|| panic!("a private source was not sealed"))
    }
}

impl PrivatePage {
    pub(super) fn read_at(
        &self,
        context: &mut ThreadContext,
        offset: usize,
        into: &mut [u8],
    ) -> bool {
        match self {
            Self::Shared { source, .. } => {
                source.with_frame(context, |frame| frame.read_at(offset, into))
            }
            Self::Owned(frame) => frame.read_at(offset, into),
        }
    }

    pub(super) fn fill(
        &self,
        context: &mut ThreadContext,
        address: &mut AddressSpace,
        tables: &mut Earmark,
        at: u64,
    ) -> Result<(), MapError> {
        let Self::Shared { source, .. } = self else {
            panic!("a new private mapping has no shared page");
        };
        source.with_frame(context, |frame| {
            address.map_frame(at, FrameRef::Sealed(frame), UserAccess::Read, tables)
        })
    }

    pub(super) fn clear(
        &self,
        context: &mut ThreadContext,
        address: &mut AddressSpace,
        at: u64,
    ) -> Flush {
        let cleared = match self {
            Self::Shared { source, .. } => source.with_frame(context, |frame| {
                address.clear_frame(at, FrameRef::Sealed(frame))
            }),
            Self::Owned(frame) => address.clear_frame(at, FrameRef::Writable(frame)),
        };
        match cleared {
            Ok(flush) => flush,
            Err(MapError::NotMapped(_)) => Flush::none(),
            Err(reason) => panic!("a private mapping refused to clear: {reason}"),
        }
    }

    pub(super) fn write(
        &mut self,
        context: &mut ThreadContext,
        address: &mut AddressSpace,
        at: u64,
    ) {
        let Self::Shared { source, spare } = self else {
            return;
        };
        let mut frame = spare
            .take(FrameKind::ArenaData)
            .unwrap_or_else(|| panic!("a private page lost its earmark"));
        source
            .with_frame(context, |old| {
                assert!(
                    old.copy_to(&mut frame),
                    "a private initializer and its destination must contain a full page"
                );
                address.replace_read_only(at, old, &frame)
            })
            .unwrap_or_else(|reason| panic!("a private source leaf refused replacement: {reason}"))
            .wait(context);
        address
            .promote_read_only(at, &frame)
            .unwrap_or_else(|reason| panic!("a private destination leaf refused writes: {reason}"))
            .wait(context);
        *self = Self::Owned(frame);
    }
}
