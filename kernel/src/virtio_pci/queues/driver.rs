use core::sync::atomic::{AtomicU64, Ordering};

use boot_record::{Fact, Record};
use native_abi::ring::status;
use pci_config::{BARS, Msix, MsixControl};
use virtio::{Transport, common};
use world_tree::{NodeRef, WorldState};
use wost::arch::current::{
    pci::{Doorbell, DoorbellBank, DoorbellLoan, MappedBar},
    percpu,
    vtd::INTERRUPTS_PER_DOMAIN,
};
use wost::mm::DmaSegment;
use wost::sync::{Leaf, SpinLock, ThreadLock};

use super::{
    Common, Error, Profile, activate, admit, configure_queue, release, retire, retire_bar,
};
use crate::arch::current::vector;
use crate::arena::Local;
use crate::memory::{DMA_SEGMENT_BLOCKS, DmaLoan, MemoryObject};
use crate::pci::{self, MemoryBarAdmission};
use crate::process::ProcessRef;
use crate::processors::MAX_PROCESSORS;
use crate::queue::QueueRef;
use crate::thread::{self, ThreadContext};
use crate::virtio_pci::Queues;
use crate::wait::WaitQueue;
use crate::world::registry;
use crate::{info, iommu, rank, time, warn};

#[cfg(feature = "block-bench")]
pub(crate) mod bench;

#[cfg(feature = "net-bench")]
pub(crate) mod net_bench;

mod network;

pub(crate) static BLOCK: Service = Service::new(virtio::Device::Block);
pub(crate) static NETWORK: Service = Service::new(virtio::Device::Network);

const MAX_QUEUES: usize = MAX_PROCESSORS * 2;

pub(crate) struct Service {
    kind: virtio::Device,
    state: ThreadLock<rank::Storage, Driver>,
    doorbells: DoorbellBank<Connection, MAX_QUEUES>,
    interrupts: [CompletionSignal; MAX_PROCESSORS],
}

impl Service {
    const fn new(kind: virtio::Device) -> Self {
        Self {
            kind,
            state: ThreadLock::new(Driver {
                device: None,
                active: None,
                generation: 0,
            }),
            doorbells: DoorbellBank::new(),
            interrupts: [const {
                CompletionSignal {
                    sequence: AtomicU64::new(0),
                    producer: AtomicU64::new(0),
                    target: SpinLock::new(None),
                    waiters: WaitQueue::new(),
                    #[cfg(feature = "block-bench")]
                    producers: AtomicU64::new(0),
                }
            }; MAX_PROCESSORS],
        }
    }
}

#[repr(align(64))]
struct CompletionSignal {
    sequence: AtomicU64,
    producer: AtomicU64,
    // The ring an interrupt wakes: for a block shard its bound process's, for a network pair one
    // that waits for the next interrupt alone.
    target: SpinLock<Leaf, Option<QueueRef>>,
    waiters: WaitQueue,
    #[cfg(feature = "block-bench")]
    producers: AtomicU64,
}

pub(crate) const SEQUENCE_MASK: u64 = i64::MAX as u64;

struct Driver {
    device: Option<Device>,
    active: Option<Active>,
    generation: u64,
}

struct Active {
    owner: NodeRef,
    connection: Connection,
    count: usize,
    // The network pairs a handle was issued for.
    opened: [bool; MAX_PROCESSORS],
    doorbells: Doorbells,
    loan: DmaLoan,
}

type Doorbells = DoorbellLoan<'static, Connection, MAX_QUEUES>;

#[derive(Clone, Copy)]
struct Connection {
    world: NodeRef,
    process: Option<ProcessRef>,
    generation: u64,
    // What a caller that names another generation is answered.
    stale: u32,
    processors: [usize; MAX_PROCESSORS],
    queues_per_shard: usize,
}

impl Connection {
    fn check(&self, process: ProcessRef, generation: u64) -> Result<(), u32> {
        if self.generation != generation {
            return Err(self.stale);
        }
        if self.world != process.world() || self.process.is_some_and(|bound| bound != process) {
            return Err(status::DENIED);
        }
        if registry::state(process.world()) != Some(WorldState::Live) {
            return Err(status::DEAD);
        }
        Ok(())
    }

    fn check_bound(&self, process: ProcessRef, generation: u64) -> Result<(), u32> {
        self.check(process, generation)?;
        self.process.is_some().then_some(()).ok_or(status::DENIED)
    }
}

#[derive(Clone, Copy)]
struct Shard {
    cpu: usize,
    doorbells: [usize; 2],
}

struct Shards {
    entries: [Shard; MAX_PROCESSORS],
    count: usize,
}

impl Shards {
    fn as_slice(&self) -> &[Shard] {
        &self.entries[..self.count]
    }
}

struct Device {
    lease: pci::Device,
    bars: [Option<MappedBar>; BARS],
    msix: Msix,
    transport: Transport,
    base: usize,
    queue_limit: usize,
    profile: Profile,
}

impl Service {
    pub(in crate::virtio_pci) fn register(
        &self,
        context: &mut ThreadContext,
        mut lease: pci::Device,
        (common, base): (MappedBar, usize),
        transport: Transport,
        queues: Queues,
        profile: Profile,
    ) {
        let mut driver = self.state.lock();
        let at = lease.at();
        let common_bar = usize::from(transport.common.bar());
        let Some(msix) = transport.msix.filter(|_| driver.device.is_none()) else {
            release_lease(lease, retire_bar(context, at, common_bar, common));
            return;
        };
        let mut bars = core::array::from_fn(|_| None);
        bars[common_bar] = Some(common);
        let notify_bar = usize::from(transport.notify.region.bar());
        let table_bar = usize::from(msix.table().bar());
        let multiqueue = profile.multiqueue_features();
        let config = transport.device.filter(|region| {
            queues.features & multiqueue == multiqueue
                && region
                    .offset_for(profile.configured_queues_offset(), 2)
                    .is_some()
        });
        for bar in [notify_bar, table_bar]
            .into_iter()
            .chain(config.map(|region| usize::from(region.bar())))
        {
            if bars[bar].is_some() {
                continue;
            }
            match pci::open_memory_bar(&mut lease, context, bar) {
                MemoryBarAdmission::Admitted(mapping) => bars[bar] = Some(mapping),
                failed => {
                    let mut reusable = matches!(failed, MemoryBarAdmission::Refused);
                    for (bar, mapping) in bars.into_iter().enumerate() {
                        if let Some(mapping) = mapping {
                            reusable &= retire_bar(context, at, bar, mapping);
                        }
                    }
                    release_lease(lease, reusable);
                    return;
                }
            }
        }
        let mut device = Device {
            lease,
            bars,
            msix,
            transport,
            base,
            queue_limit: 1,
            profile,
        };
        if config.is_some()
            && let Ok(count) = device.configured_queues()
        {
            let count = match profile {
                Profile::Block { .. } => count.min(queues.count),
                Profile::Network => count,
            };
            device.queue_limit = usize::from(count.min(msix.vectors())).max(1);
        }
        driver.device = Some(device);
    }

    pub(crate) fn queue_memory(&self, pages: u64) -> Result<bool, u32> {
        let stride = match self.kind {
            virtio::Device::Block => virtio::block::queue::PAGES,
            virtio::Device::Network => virtio::net::PAGES,
        };
        let stride = stride as u64;
        if pages == 0 || !pages.is_multiple_of(stride) || pages > stride * MAX_PROCESSORS as u64 {
            return Err(status::DENIED);
        }
        let driver = self.state.lock();
        let device = driver.device.as_ref().ok_or(status::UNAVAILABLE)?;
        Ok(matches!(device.profile, Profile::Block { writable: true }))
    }

    pub(crate) fn attach(
        &'static self,
        owner: NodeRef,
        world: NodeRef,
        memory: Local<MemoryObject>,
        write: bool,
    ) -> Result<(u64, usize), u32> {
        let mut driver = self.state.lock();
        if driver.active.is_some() {
            return Err(status::BUSY);
        }
        if registry::state(world) != Some(WorldState::Live) {
            return Err(status::DEAD);
        }
        let generation = driver.generation.checked_add(1).ok_or(status::LIMIT)?;
        let device = driver.device.as_mut().ok_or(status::UNAVAILABLE)?;
        if write != matches!(device.profile, Profile::Block { writable: true }) {
            return Err(status::DENIED);
        }
        let mut loan = DmaLoan::take(owner, world, memory)?;
        let (mut blocks, control) = loan.backing().slices();
        let ready = device.start(&mut blocks, control).and_then(|shards| {
            device.lend_doorbells(&self.doorbells, world, generation, shards.as_slice())
        });
        let (doorbells, connection, count) = match ready {
            Ok(ready) => ready,
            Err(reason) => {
                warn!(
                    "virtio: {} driver admission refused: {reason}",
                    device.lease.at()
                );
                let (mut blocks, control) = loan.backing().slices();
                if !device.stop(&mut blocks, control) {
                    quarantine(&mut driver);
                }
                return Err(status::IO);
            }
        };
        let domains = iommu::domain_count();
        loan.admit();
        driver.generation = generation;
        driver.active = Some(Active {
            owner,
            connection,
            count,
            opened: [false; MAX_PROCESSORS],
            doorbells,
            loan,
        });
        drop(driver);
        if domains >= 2 {
            info!("{}", Record::Fact(Fact::ConcurrentDmaDomains));
        }
        if self.kind == virtio::Device::Block && count > 1 && count == percpu::online_count() {
            info!("{}", Record::Fact(Fact::VirtioBlockShards));
        }
        Ok((generation, count))
    }

    pub(crate) fn open_pair(
        &self,
        world: NodeRef,
        generation: u64,
        shard: usize,
    ) -> Result<(), u32> {
        let mut driver = self.state.lock();
        let active = driver
            .active
            .as_mut()
            .filter(|active| active.connection.generation == generation)
            .ok_or(status::DEAD)?;
        if active.connection.world != world {
            return Err(status::DENIED);
        }
        if shard >= active.count {
            return Err(status::BAD_HANDLE);
        }
        if core::mem::replace(&mut active.opened[shard], true) {
            return Err(status::BUSY);
        }
        Ok(())
    }

    pub(crate) fn addresses(
        &self,
        process: ProcessRef,
        queue: QueueRef,
        generation: u64,
        shard: usize,
        pair: u64,
    ) -> Result<(u64, u64), u32> {
        let mut critical = self.state.lock();
        let pages = critical
            .device
            .as_ref()
            .ok_or(status::DEAD)?
            .profile
            .pages();
        let active = critical.active.as_mut().ok_or(status::DEAD)?;
        active.connection.check(process, generation)?;
        if shard >= active.count || pair >= (pages / 2) as u64 {
            return Err(status::BAD_HANDLE);
        }
        let index = shard * (pages / 2) + pair as usize;
        let [outbound, inbound] = active.loan.backing().pair(index).ok_or(status::IO)?;
        let (Some(outbound), Some(inbound)) = (outbound.address(), inbound.address()) else {
            return Err(status::IO);
        };
        if active.connection.process.is_none() {
            if process.is_ending() {
                return Err(status::DEAD);
            }
            active.connection.process = Some(process);
            if self.kind == virtio::Device::Block {
                for &cpu in &active.connection.processors[..active.count] {
                    *self.interrupts[cpu].target.lock_leaf() = Some(queue);
                }
            }
            active.doorbells.set(active.connection);
        }
        Ok((outbound.get(), inbound.get()))
    }

    pub(crate) fn notify(
        &self,
        process: ProcessRef,
        generation: u64,
        index: usize,
    ) -> Result<u64, u32> {
        self.access_queue(process, generation, index, |cpu, doorbell| {
            if self.kind == virtio::Device::Network {
                self.claim_producer(cpu)?;
            }
            #[cfg(feature = "block-bench")]
            if self.kind == virtio::Device::Block {
                self.interrupts[cpu]
                    .producers
                    .fetch_or(1 << percpu::processor(), Ordering::Relaxed);
            }
            let before = self.interrupt_sequence(cpu);
            doorbell.ring();
            Ok(before)
        })?
    }

    pub(crate) fn processor(
        &self,
        process: ProcessRef,
        generation: u64,
        shard: usize,
    ) -> Result<usize, u32> {
        let index = shard.checked_mul(2).ok_or(status::BAD_HANDLE)?;
        self.access_queue(process, generation, index, |cpu, _| cpu)
    }

    fn claim_producer(&self, cpu: usize) -> Result<(), u32> {
        let producer = thread::current_id();
        if producer == 0 || percpu::processor() != cpu {
            return Err(status::DENIED);
        }
        let current = &self.interrupts[cpu].producer;
        let owner = current.load(Ordering::Relaxed);
        if owner == producer
            || (owner == 0
                && current
                    .compare_exchange(0, producer, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok())
        {
            Ok(())
        } else {
            Err(status::DENIED)
        }
    }

    pub(crate) fn on_interrupt(&self) {
        let Some(signal) = self.interrupts.get(percpu::processor()) else {
            return;
        };
        let target = {
            let mut target = signal.target.lock_leaf();
            signal.sequence.fetch_add(1, Ordering::Release);
            match self.kind {
                virtio::Device::Block => *target,
                virtio::Device::Network => target.take(),
            }
        };
        signal.waiters.wake_one();
        if let Some(target) = target {
            target.signal_device_completion();
        }
    }

    pub(crate) fn interrupt_sequence(&self, cpu: usize) -> u64 {
        self.interrupts[cpu].sequence.load(Ordering::Acquire)
    }

    // Under the driver's lock, so a loan that ended cannot leave its ring for the next one. An
    // interrupt either advanced the sequence read last here or finds the ring.
    pub(crate) fn arm(
        &self,
        process: ProcessRef,
        ring: QueueRef,
        generation: u64,
        shard: usize,
        after: u64,
    ) -> Result<(usize, u64), u32> {
        let driver = self.state.lock();
        let active = driver.active.as_ref().ok_or(status::DEAD)?;
        active.connection.check_bound(process, generation)?;
        if shard >= active.count {
            return Err(status::BAD_HANDLE);
        }
        let cpu = active.connection.processors[shard];
        let sequence = || self.interrupt_sequence(cpu) & SEQUENCE_MASK;
        if sequence() == after {
            *self.interrupts[cpu].target.lock_leaf() = Some(ring);
        }
        Ok((cpu, sequence()))
    }

    pub(crate) fn authorized_sequence(
        &self,
        process: ProcessRef,
        generation: u64,
        index: usize,
    ) -> Result<(usize, u64), u32> {
        self.access_queue(process, generation, index, |cpu, _| {
            (cpu, self.interrupt_sequence(cpu))
        })
    }

    pub(crate) fn wait(
        &self,
        context: &mut ThreadContext,
        process: ProcessRef,
        generation: u64,
        shard: usize,
        after: u64,
        world_deadline: u64,
    ) -> Result<u64, u32> {
        let clock = registry::clock(process.world()).ok_or(status::DEAD)?;
        let deadline = clock.to_host_ns(world_deadline);
        loop {
            if process.is_ending() {
                return Err(status::DEAD);
            }
            let (cpu, sequence) = self.access_queue(process, generation, shard, |cpu, _| {
                if self.kind == virtio::Device::Network
                    && (percpu::processor() != cpu
                        || self.interrupts[cpu].producer.load(Ordering::Relaxed)
                            != thread::current_id())
                {
                    return Err(status::DENIED);
                }
                Ok((cpu, self.interrupt_sequence(cpu)))
            })??;
            let sequence = sequence & SEQUENCE_MASK;
            if sequence != after {
                self.interrupts[cpu].waiters.wake_one();
                return Ok(sequence);
            }
            if !time::is_calibrated() {
                return Err(status::UNAVAILABLE);
            }
            if time::now_ns() >= deadline {
                return Err(status::TIMED_OUT);
            }
            self.interrupts[cpu]
                .waiters
                .wait_until(context, Some(deadline), || {
                    self.interrupt_sequence(cpu) & SEQUENCE_MASK != after
                });
        }
    }

    fn access_queue<R>(
        &self,
        process: ProcessRef,
        generation: u64,
        index: usize,
        apply: impl FnOnce(usize, Doorbell<'_>) -> R,
    ) -> Result<R, u32> {
        if let Some(result) = self.doorbells.access(index, |connection, doorbell| {
            connection.check_bound(process, generation)?;
            Ok(apply(
                connection.processors[index / connection.queues_per_shard],
                doorbell,
            ))
        }) {
            return result;
        }
        let mut driver = self.state.lock();
        let active = driver.active.as_mut().ok_or(status::DEAD)?;
        active.connection.check_bound(process, generation)?;
        Err(status::BAD_HANDLE)
    }

    pub(crate) fn stop_world(&self, world: NodeRef) {
        self.stop(|active| active.connection.world == world || active.owner == world);
    }

    pub(crate) fn stop_process(&self, process: ProcessRef) {
        self.stop(|active| active.connection.process == Some(process));
    }

    fn stop(&self, matches: impl FnOnce(&Active) -> bool) {
        let mut driver = self.state.lock();
        let Some(Active {
            mut loan,
            connection,
            count,
            doorbells,
            ..
        }) = driver.active.take_if(|active| matches(active))
        else {
            return;
        };
        let Some(device) = driver.device.as_mut() else {
            panic!("an active driver lost its PCI device");
        };
        device.return_notify_bar(doorbells.reclaim());
        #[cfg(feature = "block-bench")]
        let mut producers = 0;
        #[cfg(feature = "net-bench")]
        let mut network_processors = 0;
        for &cpu in &connection.processors[..count] {
            let signal = &self.interrupts[cpu];
            let producer = signal.producer.swap(0, Ordering::Relaxed);
            #[cfg(feature = "net-bench")]
            if producer != 0 {
                network_processors |= 1u64 << cpu;
            }
            let _ = producer;
            #[cfg(feature = "block-bench")]
            {
                producers |= signal.producers.swap(0, Ordering::Relaxed);
            }
            let target = signal.target.lock_leaf().take();
            signal.sequence.fetch_add(1, Ordering::Release);
            signal.waiters.wake_all();
            if let Some(target) = target {
                target.signal_device_completion();
            }
        }
        let (mut blocks, control) = loan.backing().slices();
        let stopped = device.stop(&mut blocks, control);
        #[cfg(feature = "net-bench")]
        if self.kind == virtio::Device::Network {
            let generation = connection.generation;
            if stopped {
                info!(
                    "net-bench: fenced generation={generation} processors={network_processors:#x}"
                );
            } else {
                warn!("net-bench: failed fenced device retirement");
            }
        }
        #[cfg(feature = "block-bench")]
        if self.kind == virtio::Device::Block {
            if stopped {
                info!("block-bench: fenced processors={producers:#x}");
            } else {
                warn!("block-bench: failed fenced device retirement");
            }
        }
        if !stopped {
            quarantine(&mut driver);
        }
    }
}

impl Device {
    fn bar(&mut self, index: u8) -> Option<&mut MappedBar> {
        self.bars[usize::from(index)].as_mut()
    }

    fn configured_queues(&mut self) -> Result<u16, Error> {
        let config = self.transport.device.ok_or(Error::Queue)?;
        let offset = config
            .offset_for(self.profile.configured_queues_offset(), 2)
            .ok_or(Error::Queue)?;
        let common = usize::from(self.transport.common.bar());
        let generation_offset = self.base + common::CONFIG_GENERATION;
        let generation = self.bars[common]
            .as_ref()
            .ok_or(Error::Queue)?
            .read_u8(generation_offset)?;
        let count = self
            .bar(config.bar())
            .ok_or(Error::Queue)?
            .read_u16(offset)?;
        let current = self.bars[common]
            .as_ref()
            .ok_or(Error::Queue)?
            .read_u8(generation_offset)?;
        if count == 0 || current != generation {
            return Err(Error::Queue);
        }
        Ok(count)
    }

    fn start(
        &mut self,
        blocks: &mut [&mut [DmaSegment]],
        mut control: Option<&mut [DmaSegment; 2]>,
    ) -> Result<Shards, Error> {
        let pages = self.profile.pages();
        let client_pages = blocks.iter().map(|block| block.len()).sum::<usize>();
        if !client_pages.is_multiple_of(pages) {
            return Err(Error::Memory);
        }
        let limit = self
            .queue_limit
            .min(client_pages / pages)
            .min(INTERRUPTS_PER_DOMAIN);
        let mut shards = Shards {
            entries: [Shard {
                cpu: 0,
                doorbells: [0; 2],
            }; MAX_PROCESSORS],
            count: 0,
        };
        let mut destinations = [0; INTERRUPTS_PER_DOMAIN];
        for (cpu, destination) in percpu::online_targets()
            .filter(|&(cpu, _)| cpu < MAX_PROCESSORS)
            .take(limit)
        {
            destinations[shards.count] = destination;
            shards.entries[shards.count] = Shard {
                cpu,
                doorbells: [0; 2],
            };
            shards.count += 1;
        }
        if shards.count == 0 {
            return Err(Error::Queue);
        }
        let multiqueue = shards.count > 1;
        let network_control = self.profile == Profile::Network && multiqueue;
        if !network_control {
            control = None;
        }
        if network_control
            && control
                .as_deref_mut()
                .is_none_or(|pair| !pair.iter_mut().all(DmaSegment::zero))
        {
            return Err(Error::Memory);
        }
        let mut remaining = shards.count * pages;
        let mut prefix = blocks.iter_mut().map(|block| {
            let count = remaining.min(block.len());
            remaining -= count;
            &mut block[..count]
        });
        let mut segments: [&mut [DmaSegment]; DMA_SEGMENT_BLOCKS] =
            core::array::from_fn(|_| prefix.next().unwrap_or(&mut []));
        if remaining != 0
            || !segments
                .iter_mut()
                .flat_map(|block| block.iter_mut())
                .all(DmaSegment::zero)
        {
            return Err(Error::Memory);
        }
        self.lease
            .set_msix(self.msix, MsixControl::Masked)
            .ok_or(Error::Interrupt)?;
        if !matches!(
            iommu::establish(&self.lease),
            iommu::EstablishOutcome::Established
        ) {
            return Err(Error::Isolation);
        }
        let common_bar = usize::from(self.transport.common.bar());
        let mapping = self.bars[common_bar].as_ref().ok_or(Error::Queue)?;
        admit(
            &mut self.lease,
            mapping,
            &mut segments,
            control.as_deref_mut(),
        )?;
        self.program_interrupts(&destinations[..shards.count])?;
        let required = self.profile.required_features()
            | if multiqueue {
                self.profile.multiqueue_features()
            } else {
                0
            };
        let mapping = self.bars[common_bar].as_mut().ok_or(Error::Queue)?;
        let offered = Common {
            mapping,
            base: self.base,
        }
        .negotiate(required, common::EVENT_IDX)?;
        if !self.profile.supports(offered) {
            return Err(Error::Probe(super::ProbeError::Features(required)));
        }
        let count = mapping.read_u16(self.base + common::NUM_QUEUES)?;
        let (count, control_index) = match self.profile {
            Profile::Block { .. } if multiqueue => (count.min(self.configured_queues()?), None),
            Profile::Network if multiqueue => {
                let configured = self.configured_queues()?;
                let index = configured.checked_mul(2).ok_or(Error::Queue)?;
                if usize::from(configured) < shards.count || index >= count {
                    return Err(Error::Queue);
                }
                (count, Some(index))
            }
            _ => (count, None),
        };
        let queues_per_shard = self.profile.queues();
        if usize::from(count) < shards.count * queues_per_shard {
            return Err(Error::Queue);
        }
        let mut registers = Common {
            mapping: self.bars[common_bar].as_mut().ok_or(Error::Queue)?,
            base: self.base,
        };
        let config_vector = self.base + common::CONFIG_MSIX_VECTOR;
        registers
            .mapping
            .write_u16(config_vector, common::NO_VECTOR)?;
        if registers.mapping.read_u16(config_vector)? != common::NO_VECTOR {
            return Err(Error::Interrupt);
        }
        let pairs_per_shard = pages / 2;
        let mut queue_pairs = segments
            .iter()
            .flat_map(|block| block.as_chunks::<2>().0)
            .enumerate()
            .filter_map(|(index, pair)| {
                (index % pairs_per_shard < queues_per_shard).then_some(pair)
            });
        for (shard_index, shard) in shards.entries[..shards.count].iter_mut().enumerate() {
            for (queue, doorbell) in shard.doorbells[..queues_per_shard].iter_mut().enumerate() {
                *doorbell = configure_queue(
                    &mut registers,
                    self.transport.notify,
                    count,
                    self.profile,
                    (shard_index * queues_per_shard + queue) as u16,
                    shard_index as u16,
                    queue_pairs.next().ok_or(Error::Memory)?,
                )?;
            }
        }
        let control = if let (Some(index), Some(pages)) = (control_index, control) {
            let doorbell = configure_queue(
                &mut registers,
                self.transport.notify,
                count,
                Profile::Network,
                index,
                common::NO_VECTOR,
                pages,
            )?;
            Some((index, doorbell, pages))
        } else {
            None
        };
        activate(&mut registers)?;
        if let Some((index, doorbell, pages)) = control {
            self.enable_network_pairs(index, doorbell, pages, shards.count as u16)?;
        }
        self.lease
            .set_msix(self.msix, MsixControl::Enabled)
            .ok_or(Error::Interrupt)?;
        Ok(shards)
    }

    fn lend_doorbells(
        &mut self,
        bank: &'static DoorbellBank<Connection, MAX_QUEUES>,
        world: NodeRef,
        generation: u64,
        shards: &[Shard],
    ) -> Result<(Doorbells, Connection, usize), Error> {
        let mut connection = Connection {
            world,
            generation,
            // A block driver passes the number itself; a network queue handle outlives its loan.
            stale: match self.profile {
                Profile::Block { .. } => status::DENIED,
                Profile::Network => status::DEAD,
            },
            process: None,
            processors: [0; MAX_PROCESSORS],
            queues_per_shard: self.profile.queues(),
        };
        let mut offsets = [0; MAX_QUEUES];
        for (index, shard) in shards.iter().enumerate() {
            connection.processors[index] = shard.cpu;
            let width = connection.queues_per_shard;
            offsets[index * width..][..width].copy_from_slice(&shard.doorbells[..width]);
        }
        let count = shards.len();
        let bar = &mut self.bars[usize::from(self.transport.notify.region.bar())];
        let doorbells = bank
            .lend(
                bar,
                &offsets[..count * connection.queues_per_shard],
                connection,
            )
            .map_err(Error::Doorbell)?;
        Ok((doorbells, connection, count))
    }

    fn return_notify_bar(&mut self, bar: MappedBar) {
        let slot = &mut self.bars[usize::from(self.transport.notify.region.bar())];
        assert!(slot.is_none(), "a loaned notify BAR was replaced");
        *slot = Some(bar);
    }

    fn program_interrupts(&mut self, destinations: &[u32]) -> Result<(), Error> {
        let messages = iommu::installed()
            .space(self.lease.at())
            .ok_or(Error::Isolation)?
            .route_interrupts(
                match self.profile {
                    Profile::Block { .. } => vector::VIRTIO_BLOCK,
                    Profile::Network => vector::VIRTIO_NETWORK,
                },
                destinations,
            )
            .map_err(Error::Route)?;
        let msix = self.msix;
        let registers = self.bar(msix.table().bar()).ok_or(Error::Interrupt)?;
        pci::program_messages(registers, msix, messages).ok_or(Error::Interrupt)
    }

    fn stop(
        &mut self,
        blocks: &mut [&mut [DmaSegment]],
        control: Option<&mut [DmaSegment; 2]>,
    ) -> bool {
        assert!(
            blocks.len() <= DMA_SEGMENT_BLOCKS,
            "a retiring VirtIO loan exceeds its block limit"
        );
        let mut slices = blocks.iter_mut().map(|block| &mut **block);
        let mut segments: [&mut [DmaSegment]; DMA_SEGMENT_BLOCKS + 1] =
            core::array::from_fn(|_| slices.next().unwrap_or(&mut []));
        if let Some(control) = control {
            segments[DMA_SEGMENT_BLOCKS] = control;
        }
        let masked = self
            .lease
            .set_msix(self.msix, MsixControl::Disabled)
            .is_some();
        if !masked {
            warn!(
                "virtio: {} MSI-X shutdown could not be confirmed",
                self.lease.at()
            );
        }
        let retired = self.bars[usize::from(self.transport.common.bar())]
            .as_mut()
            .is_some_and(|mapping| {
                let mut registers = Common {
                    mapping,
                    base: self.base,
                };
                retire(&mut self.lease, &mut registers, &mut segments)
            });
        retired && masked
    }
}

fn quarantine(driver: &mut Driver) {
    let Some(device) = driver.device.take() else {
        return;
    };
    pci::retain_failed_release(device.lease);
    for mapping in device.bars.into_iter().flatten() {
        pci::retain_mapping(pci::MappingQuarantine::Bar {
            _bar: mapping.into_releasable(),
        });
    }
}

fn release_lease(lease: pci::Device, reusable: bool) {
    if !reusable {
        pci::retain_failed_release(lease);
        return;
    }
    let _released = release(lease);
}
