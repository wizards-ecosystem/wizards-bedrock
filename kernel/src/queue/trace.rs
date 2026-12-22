use native_abi::Rights;
use native_abi::ring::{Completion, Submission, status};
use trace_ring::{BYTES, WORDS};

use super::{Process, Queue, answer, refuse, unresolved};
use crate::object::ObjectRef;
use crate::trace;

const CHUNK: usize = 16;

pub(super) fn read(queue: &Queue, process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    match process.table.resolve(process.context, submission.handle) {
        Ok((ObjectRef::Trace, rights)) if rights.contains(Rights::READ) => {}
        Ok(_) => return refuse(token, status::DENIED),
        Err(error) => return refuse(token, unresolved(error)),
    }
    let (Some(buffer), Ok(mut at)) = (
        queue.buffer(submission.buffer),
        usize::try_from(submission.at),
    ) else {
        return refuse(token, status::BAD_BUFFER);
    };
    let mut room = submission.length as usize / BYTES;
    if room == 0 {
        return refuse(token, status::BAD_BUFFER);
    }
    let processor = submission.argument;
    // Fixed at the start, so a writer that keeps ahead cannot hold the reader here.
    let Some(end) = trace::end(processor) else {
        return refuse(token, status::NOT_FOUND);
    };
    let (mut position, mut lost) = (submission.second, 0);
    if position > end {
        return refuse(token, status::DENIED);
    }
    while position < end && room != 0 {
        let mut words = [[0; WORDS]; CHUNK];
        let Some(batch) = trace::read(processor, position, &mut words[..room.min(CHUNK)]) else {
            return refuse(token, status::NOT_FOUND);
        };
        let mut bytes = [0; CHUNK * BYTES];
        let filled = batch.records * BYTES;
        for (out, word) in bytes
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(words.as_flattened())
        {
            *out = word.to_le_bytes();
        }
        if !buffer.write(at, &bytes[..filled]) {
            return refuse(token, status::BAD_BUFFER);
        }
        at = at.saturating_add(filled);
        room -= batch.records;
        lost += batch.lost;
        position = batch.next;
    }
    Completion {
        extra: lost,
        ..answer(token, position)
    }
}
