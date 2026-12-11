use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};

use super::MappedBar;
use crate::mmio::MmioError;
use crate::sync::{Leaf, SpinLock};

const CLOSED: usize = usize::MAX;

#[derive(Clone, Copy, Debug)]
pub enum DoorbellRefusal {
    Count,
    Access(MmioError),
    Busy,
    MissingBar,
}

impl fmt::Display for DoorbellRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count => formatter.write_str("invalid number of doorbells"),
            Self::Access(error) => write!(formatter, "{error}"),
            Self::Busy => formatter.write_str("the doorbell bank has a live BAR"),
            Self::MissingBar => formatter.write_str("the notification BAR is unavailable"),
        }
    }
}

#[derive(Debug)]
pub struct DoorbellBank<T, const N: usize> {
    loaned: AtomicBool,
    routes: [AtomicUsize; N],
    ports: [Slot<T>; N],
}

#[repr(align(64))]
#[derive(Debug)]
struct Slot<T>(SpinLock<Leaf, Option<Port<T>>>);

#[derive(Debug)]
struct Port<T> {
    address: usize,
    state: T,
}

#[derive(Debug)]
pub struct Doorbell<'guard> {
    address: &'guard mut usize,
    value: u16,
}

impl Doorbell<'_> {
    pub fn ring(self) {
        fence(Ordering::SeqCst);
        let register = core::ptr::without_provenance_mut::<u16>(*self.address);
        // SAFETY: the slot guard holds the loaned, aligned BAR halfword until this store completes.
        unsafe { register.write_volatile(self.value) };
    }
}

#[must_use = "the BAR loan must stay live while its doorbells are available"]
#[derive(Debug)]
pub struct DoorbellLoan<'bank, T, const N: usize> {
    bank: &'bank DoorbellBank<T, N>,
    bar: Option<MappedBar>,
}

impl<T: Copy, const N: usize> DoorbellBank<T, N> {
    pub const fn new() -> Self {
        Self {
            loaned: AtomicBool::new(false),
            routes: [const { AtomicUsize::new(CLOSED) }; N],
            ports: [const { Slot(SpinLock::new(None)) }; N],
        }
    }

    pub fn lend(
        &self,
        bar: &mut Option<MappedBar>,
        offsets: &[usize],
        state: T,
    ) -> Result<DoorbellLoan<'_, T, N>, DoorbellRefusal> {
        if offsets.is_empty() || offsets.len() > N || offsets.len() > usize::from(u16::MAX) + 1 {
            return Err(DoorbellRefusal::Count);
        }
        let mapping = bar.as_ref().ok_or(DoorbellRefusal::MissingBar)?;
        let mut addresses = [0; N];
        for (address, &offset) in addresses.iter_mut().zip(offsets) {
            *address = mapping
                .region
                .halfword_address(offset)
                .map_err(DoorbellRefusal::Access)?;
        }
        if self.loaned.swap(true, Ordering::AcqRel) {
            return Err(DoorbellRefusal::Busy);
        }
        let bar = bar.take();
        for (index, &offset) in offsets.iter().enumerate() {
            let port = offsets[..index]
                .iter()
                .position(|&prior| prior == offset)
                .unwrap_or(index);
            if port == index {
                *self.ports[port].0.lock_leaf() = Some(Port {
                    address: addresses[index],
                    state,
                });
            }
            self.routes[index].store(port, Ordering::Release);
        }
        Ok(DoorbellLoan { bank: self, bar })
    }

    pub fn access<R>(&self, index: usize, apply: impl FnOnce(&T, Doorbell<'_>) -> R) -> Option<R> {
        let route = self.routes.get(index)?;
        let port = route.load(Ordering::Acquire);
        let mut slot = self.ports.get(port)?.0.lock_leaf();
        if route.load(Ordering::Acquire) != port {
            return None;
        }
        let entry = slot.as_mut()?;
        let doorbell = Doorbell {
            address: &mut entry.address,
            value: index as u16,
        };
        Some(apply(&entry.state, doorbell))
    }
}

impl<T: Copy, const N: usize> Default for DoorbellBank<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy, const N: usize> DoorbellLoan<'_, T, N> {
    pub fn set(&mut self, state: T) {
        for slot in &self.bank.ports {
            if let Some(port) = slot.0.lock_leaf().as_mut() {
                port.state = state;
            }
        }
    }

    pub fn reclaim(mut self) -> MappedBar {
        self.withdraw();
        let Some(bar) = self.bar.take() else {
            unreachable!("a live doorbell loan has its BAR");
        };
        bar
    }
}

impl<T, const N: usize> DoorbellLoan<'_, T, N> {
    fn withdraw(&self) {
        for route in &self.bank.routes {
            route.store(CLOSED, Ordering::Release);
        }
        for slot in &self.bank.ports {
            *slot.0.lock_leaf() = None;
        }
        self.bank.loaned.store(false, Ordering::Release);
    }
}

impl<T, const N: usize> Drop for DoorbellLoan<'_, T, N> {
    fn drop(&mut self) {
        if self.bar.is_some() {
            self.withdraw();
        }
    }
}
