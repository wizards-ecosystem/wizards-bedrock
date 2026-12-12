pub(crate) use bedrock_sha256::digest;

#[expect(
    clippy::std_instead_of_core,
    reason = "core::io::ErrorKind is unstable"
)]
pub(crate) fn digest_reader(mut reader: impl std::io::Read) -> std::io::Result<(u64, [u8; 32])> {
    let mut hasher = bedrock_sha256::Hasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = std::io::Read::read(&mut reader, &mut buffer)?;
        if read == 0 {
            return Ok((hasher.bytes(), hasher.finish()));
        }
        hasher
            .update(&buffer[..read])
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    }
}

pub(crate) fn hex(digest: &[u8; 32]) -> String {
    digest
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            text.push_str(&format!("{byte:02x}"));
            text
        })
}
