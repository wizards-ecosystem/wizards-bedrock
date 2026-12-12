use native_abi::ring::{Opcode, Submission, status};
use native_abi::witness::image_store::{DATA_BYTE, DATA_BYTES, DATA_DIGEST, SUPERVISOR_AGREED};
use native_abi::{PAGE_BYTES, wait, witness};
use witness_rt::Entry;

use crate::boot_program::{BootGrants, BootProgram, Child, Failure, STACK_PAGES};
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, service, with_world};

pub(super) fn exercise(program: &mut BootProgram, store: u64) -> Result<u64, Failure> {
    let open = image_open(store);
    let mut unknown = DATA_DIGEST;
    unknown[31] ^= 1;
    program.data.write(0, &unknown);
    if !matches!(
        program.session.submit(open),
        Err(Failure::Refused(Opcode::ImageOpen, status::NOT_FOUND))
    ) {
        return Err(Failure::Child);
    }
    program.data.write(0, &DATA_DIGEST);
    let image = program.session.submit(open)?.value;
    with_world(program, CHILD_FRAMES_PER_COLOUR, |program, world| {
        let before = service(program, world)?.1;
        let child = program.spawn(Child {
            world,
            argument: witness::behaviour::STORED_IMAGE,
            stack_pages: STACK_PAGES,
            grants: Some(BootGrants {
                image_store: Some(store),
                stored_image: Some(image),
                ..BootGrants::default()
            }),
        })?;
        if program.wait(child)? != (wait::EXITED, witness::AGREED)
            || service(program, world)?.1 <= before
        {
            return Err(Failure::Child);
        }
        Ok(())
    })?;
    Ok(SUPERVISOR_AGREED)
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    const THROUGH_EOF: usize = DATA_BYTES - PAGE_BYTES + 8;
    let (mut session, mut data, grants) = BootGrants::open(entry)?;
    let store = grants.image_store.ok_or(Failure::Bootstrap)?;
    let image = grants.stored_image.ok_or(Failure::Bootstrap)?;
    data.write(0, &DATA_DIGEST);
    if !matches!(
        session.submit(image_open(store)),
        Err(Failure::Refused(Opcode::ImageOpen, status::DEAD))
    ) {
        return Err(Failure::Child);
    }
    let mut response = [0xcc; 32];
    data.write(0, &response);
    let read = Submission {
        handle: image,
        offset: (PAGE_BYTES - 8) as u64,
        length: response.len() as u32,
        ..Submission::simple(Opcode::ImageRead, 0, 0)
    };
    let count = session.submit(read)?.value;
    data.read(0, &mut response);
    if count != THROUGH_EOF as u64
        || response[..8] != [0; 8]
        || response[8..THROUGH_EOF] != [DATA_BYTE; DATA_BYTES - PAGE_BYTES]
        || response[THROUGH_EOF..] != [0xcc; 32 - THROUGH_EOF]
        || session
            .submit(Submission {
                offset: u64::MAX,
                ..read
            })?
            .value
            != 0
    {
        return Err(Failure::Child);
    }
    Ok(())
}

fn image_open(handle: u64) -> Submission {
    Submission {
        handle,
        length: DATA_DIGEST.len() as u32,
        ..Submission::simple(Opcode::ImageOpen, 0, 0)
    }
}
