use anyhow::{Context, Result, ensure};
use boot_record::{Fact, Memory, Processors, Protections, Ran, Record, Verdict};
use panic_record::OPEN_PREFIX;

// QEMU exits with `(value << 1) | 1`, so the kernel's 0x10 arrives as 33.
pub(super) const SELFTEST_PASSED: i32 = 33;

pub(super) const FULL_PROTECTIONS: Record = Record::Protections(Protections {
    write_protect: true,
    smep: true,
    smap: true,
    umip: true,
    nx: true,
});

pub(super) const SELFTEST_REQUIRED: &[Record] = &[
    Record::Fact(Fact::DmaFenceStrict),
    Record::Fact(Fact::IsolationPairedForced),
    FULL_PROTECTIONS,
];

// An unreadable record fails the boot, so no record the gate does not know passes unread.
pub(crate) fn read_record(line: &str) -> Result<Option<Record>> {
    let record = Record::parse(line)
        .transpose()
        .with_context(|| format!("reading the boot record {line:?}"))?;
    if let Some(Record::Exit(exit)) = record
        && let Some(detail) = native_abi::witness::failed_loader(exit.status)
    {
        anyhow::bail!("the ring 3 loader rejected the boot workload (detail {detail:#x})");
    }
    Ok(record)
}

pub(super) fn require_no_panic(line: &str, kernel: &str) -> Result<()> {
    ensure!(
        !line.starts_with(OPEN_PREFIX),
        "the {kernel} kernel panicked: {line}"
    );
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Records {
    required: &'static [Record],
    seen: Vec<bool>,
}

impl Records {
    pub(super) fn new(required: &'static [Record]) -> Self {
        Self {
            required,
            seen: vec![false; required.len()],
        }
    }

    pub(super) fn observe(&mut self, record: Record) {
        for (required, seen) in self.required.iter().zip(&mut self.seen) {
            *seen |= match (*required, record) {
                (Record::Ran(required), Record::Ran(actual)) => {
                    actual.processors >= required.processors
                }
                (required, actual) => required == actual,
            };
        }
    }

    pub(super) fn require_all(&self, kernel: &str) -> Result<()> {
        for (record, seen) in self.required.iter().zip(&self.seen) {
            ensure!(*seen, "the {kernel} kernel never wrote `{record}`");
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Selftest {
    records: Records,
    failed: Vec<String>,
    verdict: Option<Verdict>,
    colours: Option<usize>,
    processors: usize,
    online: Option<usize>,
    ran: usize,
}

impl Selftest {
    pub(super) fn new(processors: usize) -> Self {
        Self {
            records: Records::new(SELFTEST_REQUIRED),
            failed: Vec::new(),
            verdict: None,
            colours: None,
            processors,
            online: None,
            ran: 0,
        }
    }

    pub(super) fn observe(&mut self, line: &str) -> Result<()> {
        ensure!(
            self.verdict.is_none(),
            "the self-test kernel printed serial data after its final verdict"
        );
        require_no_panic(line, "self-test")?;
        // Names for the message only; the verdict record alone decides.
        if let Some(name) = line
            .strip_prefix("[error] selftest: ")
            .and_then(|message| message.strip_suffix(" FAILED"))
        {
            self.failed.push(name.to_string());
        }
        match read_record(line)? {
            Some(Record::Verdict(verdict)) => self.verdict = Some(verdict),
            Some(Record::Memory(Memory { colours })) => self.colours = Some(colours),
            Some(Record::Processors(Processors { online })) => self.online = Some(online),
            Some(Record::Ran(Ran { processors })) => self.ran = self.ran.max(processors),
            Some(record) => self.records.observe(record),
            None => {}
        }
        Ok(())
    }

    pub(super) fn conclude(self, exit: Option<i32>) -> Result<()> {
        let verdict = self
            .verdict
            .context("QEMU exited without a self-test verdict record")?;
        ensure!(
            verdict.is_clean_pass(),
            "the self-test verdict passed {} of {} checks with {} failures: {}",
            verdict.passed,
            verdict.expected,
            verdict.failed,
            self.failed.join("; ")
        );
        ensure!(
            exit == Some(SELFTEST_PASSED),
            "the self-test verdict record contradicts its debug-exit status ({exit:?})"
        );
        // Sibling worlds with disjoint colour masks need more than one colour to exist.
        let colours = self
            .colours
            .context("the self-test kernel never wrote its `memory` record")?;
        ensure!(
            colours > 1,
            "the self-test machine has {colours} cache colour, so colour masks cannot differ"
        );
        let online = self
            .online
            .context("the self-test kernel never wrote its `processors` record")?;
        ensure!(
            online == self.processors,
            "the self-test machine has {} processors but {online} came online",
            self.processors
        );
        ensure!(
            self.ran == self.processors,
            "the self-test machine has {} processors but threads ran on {}",
            self.processors,
            self.ran
        );
        self.records.require_all("self-test")
    }
}

// Guest bytes are untrusted, so terminal controls never reach the operator's console.
pub(super) fn escaped(line: &[u8]) -> String {
    let visible = line.strip_suffix(b"\n").unwrap_or(line);
    let visible = visible.strip_suffix(b"\r").unwrap_or(visible);
    let mut escaped = String::with_capacity(visible.len());
    for &byte in visible {
        if (b' '..=b'~').contains(&byte) {
            escaped.push(char::from(byte));
        } else {
            escaped.push_str(&format!("\\x{byte:02x}"));
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::{Record, read_record};
    use boot_record::Exit;
    use native_abi::witness;

    #[test]
    fn a_loader_failure_ends_the_boot_even_when_the_kernel_settled() {
        let child = Record::Exit(Exit { status: 5 });
        assert_eq!(
            read_record(&format!("[info ] {child}")).ok(),
            Some(Some(child))
        );
        let failed = Record::Exit(Exit {
            status: witness::loader_failure(5),
        });
        assert!(read_record(&format!("[info ] {failed}")).is_err());
    }
}
