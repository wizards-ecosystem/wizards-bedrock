use crate::claims::FunctionLease;
use crate::command_state::CommandPhase;
use crate::{
    Address, BARS, Capability, CommandState, EnableError, FunctionAuthority, FunctionClaims,
    PROBE_DISABLED, header,
};

const INITIATE: u32 = 1 << 15;
// Requests that skip the caches, or carry a borrowed function number.
const NO_SNOOP: u32 = 1 << 11;
const PHANTOM_FUNCTIONS: u32 = 1 << 9;
const CONTROL_BITS: u32 = 0xffff;
const TRANSACTIONS_PENDING: u32 = 1 << 21;

// Where an endpoint that promises a function level reset keeps its device control.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FunctionLevelReset {
    control: u16,
}

impl FunctionLevelReset {
    pub const ID: u8 = 0x10;
    const ENDPOINT: u32 = 0;
    const INTEGRATED_ENDPOINT: u32 = 9;
    const OFFERED: u32 = 1 << 28;

    pub fn read(
        capability: Capability,
        configuration: impl FnOnce(u16) -> Option<u32>,
    ) -> Option<Self> {
        let kind = capability.header() >> 20 & 0xf;
        let offered = capability.read_word(4, configuration).ok()? & Self::OFFERED != 0;
        (capability.id() == Self::ID
            && capability.fits(12)
            && offered
            && matches!(kind, Self::ENDPOINT | Self::INTEGRATED_ENDPOINT))
        .then_some(Self {
            control: capability.offset() + 8,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResetAccess {
    Read,
    // Status halves are write-one-to-clear, so they are written as zero.
    Write(u32),
}

// A function between the start of its reset and the return of its configuration.
#[derive(PartialEq, Eq, Debug)]
#[must_use = "a function in reset has lost its configuration"]
pub struct ResettingFunction {
    lease: FunctionLease,
    at: FunctionLevelReset,
    control: u32,
    bars: [u32; BARS],
}

// `None` while an earlier request of the function is still in flight.
pub fn begin_reset<const N: usize>(
    functions: &FunctionClaims<N>,
    authority: &FunctionAuthority,
    state: &CommandState,
    at: FunctionLevelReset,
    mut access: impl FnMut(Address, ResetAccess) -> Option<u32>,
) -> Result<Option<ResettingFunction>, EnableError> {
    crate::verify_bus_master_fence(functions, authority, state, |at, _| {
        access(at, ResetAccess::Read)
    })?;
    let function = authority.address();
    let control_at = function.at(at.control).ok_or(EnableError::Access)?;
    let control = access(control_at, ResetAccess::Read).ok_or(EnableError::Access)?;
    if control & TRANSACTIONS_PENDING != 0 {
        return Ok(None);
    }
    let mut bars = [0; BARS];
    for (index, bar) in bars.iter_mut().enumerate() {
        *bar =
            access(bar_address(function, index)?, ResetAccess::Read).ok_or(EnableError::Access)?;
    }
    let control = control & CONTROL_BITS & !(NO_SNOOP | PHANTOM_FUNCTIONS);
    access(control_at, ResetAccess::Write(control | INITIATE)).ok_or(EnableError::Access)?;
    Ok(Some(ResettingFunction {
        lease: authority.lease,
        at,
        control,
        bars,
    }))
}

// Gives the function its configuration back once it answers; `None` while it does not. Its
// decoding must have gone off by itself, which shows that the reset happened.
pub fn finish_reset<const N: usize>(
    functions: &FunctionClaims<N>,
    authority: &FunctionAuthority,
    state: &CommandState,
    resetting: &ResettingFunction,
    mut access: impl FnMut(Address, ResetAccess) -> Option<u32>,
) -> Result<Option<()>, EnableError> {
    if resetting.lease != authority.lease
        || !functions.holds(authority)
        || !functions.commands.holds(authority, state.lease)
        || state.phase != CommandPhase::Installed
    {
        return Err(EnableError::Stale);
    }
    let function = authority.address();
    let mut read = |at| access(at, ResetAccess::Read).ok_or(EnableError::Access);
    let identity = read(function.at(header::VENDOR).ok_or(EnableError::Access)?)?;
    // The reserved vendor 1 stands for a function that is not ready yet.
    if crate::is_absent(identity as u16) || identity as u16 == 1 {
        return Ok(None);
    }
    let command_at = state.lease.command_address();
    let command = read(command_at)? as u16;
    if state.installed & PROBE_DISABLED == 0 || command & PROBE_DISABLED != 0 {
        return Err(EnableError::Changed(command));
    }
    let mut put = |at, value, kept: u32| {
        access(at, ResetAccess::Write(value)).ok_or(EnableError::Access)?;
        let found = access(at, ResetAccess::Read).ok_or(EnableError::Access)?;
        if found & kept == value & kept {
            Ok(())
        } else {
            Err(EnableError::Refused(found as u16))
        }
    };
    for (index, bar) in resetting.bars.into_iter().enumerate() {
        put(bar_address(function, index)?, bar, u32::MAX)?;
    }
    let control_at = function
        .at(resetting.at.control)
        .ok_or(EnableError::Access)?;
    put(
        control_at,
        resetting.control,
        NO_SNOOP | PHANTOM_FUNCTIONS | INITIATE,
    )?;
    put(command_at, u32::from(state.installed), CONTROL_BITS)?;
    Ok(Some(()))
}

fn bar_address(function: Address, index: usize) -> Result<Address, EnableError> {
    u16::try_from(index * 4)
        .ok()
        .and_then(|offset| function.at(header::BAR0 + offset))
        .ok_or(EnableError::Access)
}
