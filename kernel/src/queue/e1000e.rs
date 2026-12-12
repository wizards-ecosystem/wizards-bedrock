use native_abi::ring::{Completion, Submission, status};

use super::{Process, answer, refuse};
use crate::{e1000e, thread};

pub(super) fn queue(process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let Some(caller) =
        thread::current_process().filter(|caller| caller.world() == process.here.world)
    else {
        return refuse(token, status::DENIED);
    };
    let Ok(pair) = usize::try_from(submission.offset) else {
        return refuse(token, status::BAD_HANDLE);
    };
    match e1000e::addresses(caller, submission.argument, pair) {
        Ok((tx, rx)) => Completion {
            extra: rx,
            ..answer(token, tx)
        },
        Err(code) => refuse(token, code),
    }
}
