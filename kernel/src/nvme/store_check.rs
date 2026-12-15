use alloc::vec::Vec;
use bedrock_sha256::digest;
use core::fmt;

use image_store::{BLOCK_BYTES, Error, Medium, Owner, Store};
use native_abi::witness::image_store::{DATA_BYTE, DATA_BYTES, DATA_DIGEST};
use nvme::StoreStep;

use super::store::{StoreAdmissionError, StoreGrant, StoreMedium};
use super::{BringUpError, STORAGE};
use crate::{info, storage::StoreProvision};

const OWNER: Owner = [0x42; 32];
const NEXT_OWNER: Owner = [0x24; 32];

static ZERO_BLOCK: [u8; BLOCK_BYTES] = [0; BLOCK_BYTES];

#[derive(Debug)]
pub(crate) enum StoreExerciseError {
    NoController,
    Admission(StoreAdmissionError),
    Device(BringUpError),
    Store(Error),
    Contract(&'static str),
}

impl fmt::Display for StoreExerciseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoController => formatter.write_str("no NVMe controller was selected"),
            Self::Admission(reason) => write!(formatter, "scratch admission: {reason}"),
            Self::Device(reason) => write!(formatter, "normal NVMe shutdown: {reason}"),
            Self::Store(reason) => write!(formatter, "image store: {reason:?}"),
            Self::Contract(reason) => formatter.write_str(reason),
        }
    }
}

impl From<Error> for StoreExerciseError {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

pub(crate) fn exercise_store(
    provision: StoreProvision,
    loader: &[u8],
) -> Result<Option<Vec<u8>>, StoreExerciseError> {
    let mut held = STORAGE.lock();
    let controller = held.raw().ok_or(StoreExerciseError::NoController)?;
    let step = provision.step();
    let mut medium =
        StoreMedium::open(controller, provision).map_err(StoreExerciseError::Admission)?;
    let native_bytes = medium.block_bytes();
    let result = operate(&mut medium, step, loader);
    let shutdown = medium.shutdown();
    let restored = result?;
    shutdown.map_err(StoreExerciseError::Device)?;
    info!("nvme-store: {step:?} complete on {native_bytes}-byte blocks, clean shutdown");
    Ok(restored)
}

pub(crate) fn serve_store(provision: StoreProvision) -> Result<StoreGrant, StoreExerciseError> {
    let mut held = STORAGE.lock();
    let controller = held.raw().ok_or(StoreExerciseError::NoController)?;
    let medium = StoreMedium::open(controller, provision).map_err(StoreExerciseError::Admission)?;
    let native_bytes = medium.block_bytes();
    let (mount, grant) = medium.serve(OWNER)?;
    held.mounted = Some(mount);
    info!("nvme-store: Serve complete on {native_bytes}-byte blocks, read only");
    Ok(grant)
}

pub(crate) fn mount_world_store(provision: StoreProvision) -> Result<(), StoreExerciseError> {
    require(
        provision.step() == StoreStep::Worlds,
        "expected an exclusive world store lease",
    )?;
    let mut held = STORAGE.lock();
    let controller = held.raw().ok_or(StoreExerciseError::NoController)?;
    let mut medium =
        StoreMedium::open(controller, provision).map_err(StoreExerciseError::Admission)?;
    let native_bytes = medium.block_bytes();
    let mount = match medium.claim_worlds() {
        Ok(mount) => mount,
        Err(reason) => {
            medium.shutdown().map_err(StoreExerciseError::Device)?;
            return Err(reason.into());
        }
    };
    held.mounted = Some(mount);
    info!("nvme-store: Worlds complete on {native_bytes}-byte blocks, exclusive");
    Ok(())
}

fn operate(
    medium: &mut StoreMedium<'_>,
    step: StoreStep,
    loader: &[u8],
) -> Result<Option<Vec<u8>>, StoreExerciseError> {
    let mut scratch = Vec::new();
    scratch
        .try_reserve_exact(loader.len())
        .map_err(|_| Error::Capacity)?;
    scratch.extend_from_slice(loader);
    let last = scratch.last_mut().ok_or(Error::Bounds)?;
    *last ^= 0xa5;
    let original = digest(loader);
    let changed = digest(&scratch);
    let old = [original, changed, DATA_DIGEST];
    match step {
        StoreStep::Publish => {
            let past_end = medium.blocks();
            require(
                matches!(medium.write(past_end, &ZERO_BLOCK), Err(Error::Bounds))
                    && matches!(medium.write(u64::MAX, &ZERO_BLOCK), Err(Error::Bounds)),
                "the scratch capability admitted an out-of-range write",
            )?;
            let mut store = Store::claim(medium, OWNER)?;
            let first = store.publish(loader)?;
            let clone = store.publish(&scratch)?;
            let served = store.publish_from(DATA_BYTES as u64, DATA_DIGEST, |offset, into| {
                into.fill(if offset == 0 { 0 } else { DATA_BYTE });
                Ok(())
            })?;
            require(
                first.digest == original
                    && clone.digest == changed
                    && clone.chunks_written == 1
                    && clone.chunks_reused > 0
                    && served.chunks_written == 1,
                "the loader clone did not share unchanged chunks",
            )?;
            read_image(&mut store, &scratch)?;
            let restored = read_image(&mut store, loader)?;
            info!(
                "nvme-store: published {} loader bytes, clone reused {} chunks",
                loader.len(),
                clone.chunks_reused
            );
            Ok(Some(restored))
        }
        StoreStep::Reassign => {
            let mut store = Store::open(medium, OWNER)?;
            let restored = read_image(&mut store, loader)?;
            read_image(&mut store, &scratch)?;
            let mut store = store.reassign(NEXT_OWNER)?;
            require_hidden(&mut store, old)?;
            scratch.fill(0);
            require(
                store.publish(&scratch)?.chunks_written == 0,
                "the new owner's image was not sparse",
            )?;
            read_image(&mut store, &scratch)?;
            Ok(Some(restored))
        }
        StoreStep::Reopen => {
            require(
                matches!(Store::open(medium, OWNER), Err(Error::WrongOwner)),
                "previous owner reopened the store",
            )?;
            let mut store = Store::open(medium, NEXT_OWNER)?;
            require_hidden(&mut store, old)?;
            scratch.fill(0);
            read_image(&mut store, &scratch)?;
            Ok(None)
        }
        StoreStep::Serve | StoreStep::Worlds => {
            Err(StoreExerciseError::Contract("expected a persistent lease"))
        }
    }
}

fn require_hidden(
    store: &mut Store<'_, StoreMedium<'_>>,
    old: [image_store::Digest; 3],
) -> Result<(), StoreExerciseError> {
    for key in old {
        require(
            matches!(store.len(key), Err(Error::NotFound)),
            "a prior owner's digest remained visible",
        )?;
    }
    Ok(())
}

fn read_image(
    store: &mut Store<'_, StoreMedium<'_>>,
    expected: &[u8],
) -> Result<Vec<u8>, StoreExerciseError> {
    let key = digest(expected);
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(expected.len())
        .map_err(|_| Error::Capacity)?;
    bytes.resize(expected.len(), 0xcc);
    require(
        store.len(key)? == expected.len() as u64
            && store.read(key, 0, &mut bytes)? == expected.len()
            && bytes == expected,
        "the retrieved bytes differ from the boot module",
    )?;
    Ok(bytes)
}

fn require(condition: bool, message: &'static str) -> Result<(), StoreExerciseError> {
    condition
        .then_some(())
        .ok_or(StoreExerciseError::Contract(message))
}
