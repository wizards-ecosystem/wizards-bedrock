use core::sync::atomic::Ordering;

use crate::{devfs, fs, info, interrupts, iommu, nvme, pci, thread, tmpfs, vfs, warn};
use boot_record::{Fact, Record};

#[derive(Debug)]
pub(crate) struct StoreProvision {
    address: pci_config::Address,
    step: ::nvme::StoreStep,
}

impl StoreProvision {
    pub(crate) fn step(&self) -> ::nvme::StoreStep {
        self.step
    }

    pub(crate) fn address(&self) -> pci_config::Address {
        self.address
    }

    fn from_firmware(rsdp: u64) -> Option<Self> {
        use acpi_tables::Sdt;
        use wost::arch::current::cpu::{self, DmaHandoffPlatform};

        if cpu::dma_handoff_platform() != Some(DmaHandoffPlatform::QemuTcg) {
            return None;
        }
        let bytes = crate::acpi::find_unique_table(rsdp, Sdt::NVME_SCRATCH).ok()?;
        let [bus, device, function, step] = *bytes.get(Sdt::LEN..)? else {
            return None;
        };
        if bytes[8] != 1 {
            return None;
        }
        let step = match step {
            1 => ::nvme::StoreStep::Publish,
            2 => ::nvme::StoreStep::Reassign,
            3 => ::nvme::StoreStep::Reopen,
            4 => ::nvme::StoreStep::Serve,
            _ => return None,
        };
        let address = pci_config::Address::new(bus, device, function, 0)?;
        Some(Self { address, step })
    }
}

pub(crate) fn survey_the_bus(
    context: &mut thread::ThreadContext,
    rsdp: Option<u64>,
    dma_non_requester: Option<pci_config::QualifiedNonRequester>,
    dma_quiesced: Option<pci_config::QuiescedIsaRequester>,
) -> Option<StoreProvision> {
    let dma_ready = iommu::establish_fabric_boundary(context);
    if !dma_ready {
        warn!("iommu: no early default-deny PCI boundary; storage and interrupts stay closed");
    }

    if let Some(rsdp) = rsdp {
        pci::activate_ecam(context, rsdp);
    }

    let topology_ready = match pci::snapshot_topology(dma_non_requester, dma_quiesced) {
        Ok(()) => {
            info!("pci: complete segment-zero topology sealed");
            true
        }
        Err(reason) => {
            warn!("pci: DMA topology refused: {reason}");
            false
        }
    };

    let dma_ready = dma_ready && topology_ready && iommu::seal_requesters();
    let mut selection = Selection::Seeking;
    let mut storage = 0;
    let surveyed = pci::enumerate(|function| {
        if function.class.is_nvme() {
            storage += 1;
            if matches!(selection, Selection::Seeking) {
                selection = try_controller(context, function.at, storage);
            }
        }
    });

    let Some(survey) = surveyed else {
        warn!("pci: configuration space did not answer");
        return None;
    };
    info!(
        "pci: {} functions across {} bus(es), {} bridge(s), highest {:#04x}, {storage} nvme",
        survey.functions, survey.buses, survey.bridges, survey.highest_bus
    );

    if topology_ready {
        crate::virtio_pci::discover(
            context,
            dma_ready && !matches!(selection, Selection::Halted),
            rsdp,
        );
    }
    if dma_ready && !matches!(selection, Selection::Halted) {
        crate::e1000e::discover(context);
    }
    let interrupt_boundary = iommu::is_interrupt_boundary_active();
    if !interrupt_boundary {
        warn!("iommu: PCI interrupt isolation is incomplete; maskable interrupts stay off");
    }

    interrupts::PCI_INTERRUPT_BOUNDARY.store(interrupt_boundary, Ordering::Release);
    match selection {
        Selection::Selected => {
            if let Some(provision) = rsdp.and_then(StoreProvision::from_firmware) {
                return Some(provision);
            }
            mount_the_volume();
        }
        Selection::Seeking if storage == 0 => {
            info!("pci: no nvme controller; nothing to claim");
        }
        Selection::Seeking => {
            info!("nvme: no usable controller");
            info!("{}", Record::Fact(Fact::NvmeNone));
        }
        Selection::Halted => {
            warn!("nvme: selection stopped because a candidate could not be retired");
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Selection {
    Seeking,
    Selected,
    Halted,
}

#[derive(Debug)]
enum CandidateStage {
    Prepared(pci::Device, nvme::DisabledController, Isolation),
    Admitted(pci::Device, nvme::BusMasterAdmittedController),
    Retire(pci::Device),
    Settled(Selection),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Isolation {
    Pending,
    Established,
}

impl CandidateStage {
    // Selection stays halted until a stage puts its result back.
    fn take(&mut self) -> Self {
        core::mem::replace(self, Self::Settled(Selection::Halted))
    }

    fn take_prepared(&mut self) -> Option<(pci::Device, nvme::DisabledController)> {
        match self.take() {
            Self::Prepared(device, prepared, Isolation::Established) => Some((device, prepared)),
            other => {
                *self = other;
                None
            }
        }
    }

    fn take_admitted(&mut self) -> Option<(pci::Device, nvme::BusMasterAdmittedController)> {
        match self.take() {
            Self::Admitted(device, admitted) => Some((device, admitted)),
            other => {
                *self = other;
                None
            }
        }
    }
}

// Each stage returns its owners here, so one stage frame at a time sits on the boot stack.
fn try_controller(
    context: &mut thread::ThreadContext,
    at: pci_config::Address,
    ordinal: usize,
) -> Selection {
    let mut stage = claim_candidate(at, ordinal, context);
    let device = loop {
        if matches!(&stage, CandidateStage::Prepared(_, _, Isolation::Pending)) {
            isolate_candidate(&mut stage);
            continue;
        }
        stage = match stage {
            CandidateStage::Prepared(..) => admit_candidate(&mut stage, context),
            CandidateStage::Admitted(..) => start_candidate(&mut stage, context, ordinal),
            CandidateStage::Retire(device) => break device,
            CandidateStage::Settled(selection) => return selection,
        };
    };
    retire_candidate(device, ordinal)
}

fn claim_candidate(
    at: pci_config::Address,
    ordinal: usize,
    context: &mut thread::ThreadContext,
) -> CandidateStage {
    let mut device = match pci::lease(at) {
        Ok(device) => device,
        Err(reason) => return CandidateStage::Settled(refused_lease(at, reason)),
    };
    let (vendor, model) = device.identity();
    info!(
        "nvme: claimed {:02x}:{:02x}.{} — {vendor:04x}:{model:04x}",
        at.bus(),
        at.device(),
        at.function()
    );

    let registers = match pci::open_memory_bar(&mut device, context, 0) {
        pci::MemoryBarAdmission::Admitted(registers) => registers,
        pci::MemoryBarAdmission::Refused => return CandidateStage::Retire(device),
        pci::MemoryBarAdmission::Quarantined => {
            pci::retain_failed_release(device);
            return CandidateStage::Settled(Selection::Halted);
        }
    };
    let prepared = match nvme::prepare(context, registers, at) {
        nvme::PrepareOutcome::Prepared(prepared) => prepared,
        nvme::PrepareOutcome::Failed(failure) => {
            return failed_preparation(failure, device, ordinal);
        }
    };
    CandidateStage::Prepared(device, prepared, Isolation::Pending)
}

// Borrows the stage, so the prepared controller stays out of the VT-d establishment frame.
fn isolate_candidate(stage: &mut CandidateStage) {
    let outcome = match stage {
        CandidateStage::Prepared(device, _, Isolation::Pending) => iommu::establish(device),
        _ => return,
    };
    match outcome {
        iommu::EstablishOutcome::Established => {}
        iommu::EstablishOutcome::Unavailable => {
            warn!("storage: no DMA isolation");
            info!("{}", Record::Fact(Fact::StorageUnisolated));
        }
        iommu::EstablishOutcome::Quarantined => {
            quarantine_isolation(stage);
            return;
        }
    }
    let CandidateStage::Prepared(_, _, isolation) = stage else {
        panic!("the isolation stage lost its prepared candidate");
    };
    *isolation = Isolation::Established;
}

fn quarantine_isolation(stage: &mut CandidateStage) {
    let CandidateStage::Prepared(device, prepared, Isolation::Pending) = stage.take() else {
        panic!("an isolation quarantine lost its prepared candidate");
    };
    warn!("storage: DMA isolation state is uncertain; selection halted");
    nvme::keep_iommu_quarantine(prepared, device);
    *stage = CandidateStage::Settled(Selection::Halted);
}

fn refused_lease(at: pci_config::Address, reason: pci::ClaimError) -> Selection {
    let bus = at.bus();
    let device_number = at.device();
    let function = at.function();
    match reason {
        pci::ClaimError::ProbeRestore(recovery) => match recovery.retry() {
            pci::ProbeRecoveryOutcome::Recovered => {
                warn!(
                    "nvme: {:02x}:{:02x}.{} probe failed but restored on retry",
                    bus, device_number, function
                );
                Selection::Seeking
            }
            pci::ProbeRecoveryOutcome::Refused(failure) => {
                warn!(
                    "nvme: {:02x}:{:02x}.{} probe restoration remains uncertain: {:?}",
                    bus,
                    device_number,
                    function,
                    failure.reason()
                );
                pci::retain_failed_probe(failure.into_recovery());
                Selection::Halted
            }
            pci::ProbeRecoveryOutcome::FunctionRetained => {
                warn!(
                    "nvme: {:02x}:{:02x}.{} probe restored but its function claim remains retained",
                    bus, device_number, function
                );
                Selection::Halted
            }
        },
        pci::ClaimError::FunctionRetained => {
            warn!(
                "nvme: {:02x}:{:02x}.{} preparation failed with its function claim retained",
                bus, device_number, function
            );
            Selection::Halted
        }
        reason => {
            warn!(
                "nvme: {:02x}:{:02x}.{} could not be claimed: {reason}",
                bus, device_number, function
            );
            Selection::Seeking
        }
    }
}

fn failed_preparation(
    failure: nvme::PrepareFailure,
    device: pci::Device,
    ordinal: usize,
) -> CandidateStage {
    let reason = failure.reason();
    let Some(quarantine) = failure.into_quarantine() else {
        return CandidateStage::Retire(device);
    };
    warn!(
        "nvme: candidate {ordinal} left uncertain controller state after {}",
        reason
    );
    nvme::keep_prepare_quarantine(quarantine, device);
    CandidateStage::Settled(Selection::Halted)
}

fn admit_candidate(
    stage: &mut CandidateStage,
    context: &mut thread::ThreadContext,
) -> CandidateStage {
    let Some((mut device, prepared)) = stage.take_prepared() else {
        return stage.take();
    };
    let admitted = match prepared.admit_bus_master(&mut device) {
        nvme::BusMasterAdmission::Admitted(admitted) => admitted,
        nvme::BusMasterAdmission::Refused(failure) => {
            warn!(
                "nvme: bus master refused after verified disable: {}",
                failure.reason()
            );
            match failure.into_disabled().retire(&mut device, context) {
                nvme::ControllerRetirement::Retired => {}
                nvme::ControllerRetirement::Quarantined(quarantine) => {
                    nvme::keep_controller_quarantine(quarantine, device);
                    return CandidateStage::Settled(Selection::Halted);
                }
            }
            return CandidateStage::Retire(device);
        }
    };
    info!("nvme: bus master on after verified controller disable");
    CandidateStage::Admitted(device, admitted)
}

fn start_candidate(
    stage: &mut CandidateStage,
    context: &mut thread::ThreadContext,
    ordinal: usize,
) -> CandidateStage {
    let Some((mut device, admitted)) = stage.take_admitted() else {
        return stage.take();
    };
    let mut controller = match nvme::start(context, &mut device, admitted) {
        Ok(controller) => controller,
        Err(failure) => {
            let reason = failure.reason();
            match failure.into_retirement() {
                nvme::ControllerRetirement::Retired => return CandidateStage::Retire(device),
                nvme::ControllerRetirement::Quarantined(quarantine) => {
                    warn!(
                        "nvme: candidate {ordinal} left uncertain controller state after {}",
                        reason
                    );
                    nvme::keep_controller_quarantine(quarantine, device);
                    return CandidateStage::Settled(Selection::Halted);
                }
            }
        }
    };

    match controller.read_blocks(0, 1) {
        Ok(()) => info!("nvme: read block 0"),
        Err(reason) => {
            warn!("nvme: block 0 could not be read: {reason}");
            let retirement = controller.retire(&mut device, context);
            iommu::report_faults();
            match retirement {
                nvme::ControllerRetirement::Retired => {}
                nvme::ControllerRetirement::Quarantined(quarantine) => {
                    nvme::keep_controller_quarantine(quarantine, device);
                    return CandidateStage::Settled(Selection::Halted);
                }
            }
            return CandidateStage::Retire(device);
        }
    }
    if let Err(reason) = device.verify_command() {
        warn!("nvme: pci command readback refused: {reason}");
        pci::retain_failed_commit(device);
        nvme::keep_uncommitted(controller);
        return CandidateStage::Settled(Selection::Halted);
    }
    nvme::keep(controller, device);
    CandidateStage::Settled(Selection::Selected)
}

fn retire_candidate(mut device: pci::Device, ordinal: usize) -> Selection {
    if let Err(reason) = device.disable_bus_master_for_retirement() {
        warn!("nvme: candidate {ordinal} bus-master fence was refused once: {reason}");
        if let Err(reason) = device.disable_bus_master_for_retirement() {
            warn!(
                "nvme: candidate {ordinal} could not prove bus mastering off after retry: {reason}; selection halted"
            );
            pci::retain_failed_release(device);
            return Selection::Halted;
        }
    }
    if !iommu::release_candidate(&device, &mut []) {
        warn!("nvme: candidate {ordinal} could not return its dma domain; selection halted");
        pci::retain_failed_release(device);
        return Selection::Halted;
    }
    if let Err(reason) = device.settle_bus_master_fence_for_retirement() {
        warn!("nvme: candidate {ordinal} safe command restoration was refused once: {reason}");
        if let Err(reason) = device.settle_bus_master_fence_for_retirement() {
            warn!(
                "nvme: candidate {ordinal} could not settle its bus-master fence after retry: {reason}; selection halted"
            );
            pci::retain_failed_release(device);
            return Selection::Halted;
        }
    }
    if let Some((reason, device)) = device.release().into_retained() {
        warn!(
            "nvme: candidate {ordinal} pci lease retirement was refused once: {}",
            reason
        );
        if let Some((reason, device)) = device.release().into_retained() {
            warn!(
                "nvme: candidate {ordinal} could not return its pci lease after retry: {}; selection halted",
                reason
            );
            pci::retain_failed_release(device);
            return Selection::Halted;
        }
    }
    info!("nvme: candidate {ordinal} retired cleanly; trying next");
    info!("{}", Record::Fact(Fact::NvmeCandidateRetired));
    Selection::Seeking
}

fn mount_the_volume() {
    let shape = fs::mount().map(|result| result.map(|volume| volume.shape()));
    match shape {
        None => {
            info!("fat32: no controller, so no volume");
            return;
        }
        Some(Err(reason)) => {
            warn!("fat32: the volume would not mount: {reason}");
            return;
        }
        Some(Ok((clusters, cluster_bytes))) => {
            info!("fat32: mounted — {clusters} clusters of {cluster_bytes} bytes");
            info!("{}", Record::Fact(Fact::Fat32Mounted));
        }
    }

    let Some(root) = vfs::root() else {
        return;
    };

    let mut files = 0usize;
    let mut directories = 0usize;
    let mut first = [0u8; 16];
    let mut first_length = 0usize;
    if let Err(reason) = vfs::enumerate(root, |name, is_directory| {
        if is_directory {
            directories += 1;
        } else {
            files += 1;
            if first_length == 0 && name.len() <= first.len() {
                first[..name.len()].copy_from_slice(name);
                first_length = name.len();
            }
        }
        true
    }) {
        warn!("fat32: the root would not list: {reason}");
        return;
    }
    info!("fat32: {files} file(s) and {directories} directory(ies) in the root");

    if first_length == 0 {
        return;
    }
    let name = &first[..first_length];
    match vfs::resolve(root, name) {
        Ok(vfs::Node::File(file)) => {
            let mut head = [0u8; 32];
            match vfs::read(file, 0, &mut head) {
                Ok(read) => info!(
                    "fat32: {} — read {read} of its bytes",
                    core::str::from_utf8(name).unwrap_or("?")
                ),
                Err(reason) => warn!("fat32: that file would not read: {reason}"),
            }
        }
        Ok(vfs::Node::Directory(_)) => warn!("fat32: a listed file resolved to a directory"),
        Ok(vfs::Node::Device(_)) => warn!("fat32: a listed file resolved to a device"),
        Err(reason) => warn!("fat32: a listed name would not resolve: {reason}"),
    }
}

pub(crate) fn survey_the_filesystems() {
    tmpfs::init();

    let mut files = 0usize;
    let mut directories = 0usize;
    let listed = vfs::enumerate(vfs::tmp_root(), |_, is_directory| {
        if is_directory {
            directories += 1;
        } else {
            files += 1;
        }
        true
    });
    match listed {
        Ok(()) => {
            info!("tmpfs: {files} file(s) and {directories} directory(ies) at the root");
            info!("{}", Record::Fact(Fact::TmpfsListed));
        }
        Err(reason) => warn!("tmpfs: the root would not list: {reason}"),
    }

    let mut resolved = 0;
    for device in devfs::DEVICES {
        match vfs::resolve(vfs::Directory::Dev, device.name()) {
            Ok(vfs::Node::Device(found)) => {
                info!(
                    "devfs: {} is {}",
                    core::str::from_utf8(found.name()).unwrap_or("?"),
                    found.describes()
                );
                resolved += usize::from(found == device);
            }
            Ok(_) => warn!("devfs: a device resolved to something with bytes in it"),
            Err(reason) => warn!("devfs: a device would not resolve: {reason}"),
        }
    }
    if resolved == devfs::DEVICES.len() {
        info!("{}", Record::Fact(Fact::DevfsResolved));
    }
}
