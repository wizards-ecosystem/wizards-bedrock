use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::paths::Paths;
use crate::sha256;

const MANIFEST: &str = "supply-chain/linux-image.txt";

#[derive(Debug)]
struct Input {
    name: String,
    digest: String,
    url: String,
}

#[derive(Debug)]
pub(crate) struct Inputs {
    rows: Vec<Input>,
    cache: PathBuf,
}

impl Inputs {
    pub(crate) fn open(paths: &Paths) -> Result<Self> {
        let text = std::fs::read_to_string(paths.root().join(MANIFEST))
            .with_context(|| format!("reading {MANIFEST}"))?;
        let rows = text
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(parse)
            .collect::<Result<_>>()?;
        let cache = paths.target_dir().join("linux-inputs");
        std::fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
        Ok(Self { rows, cache })
    }

    pub(crate) fn path(&self, name: &str) -> Result<PathBuf> {
        self.fetch(name).map(|(path, _)| path)
    }

    pub(crate) fn read(&self, name: &str) -> Result<Vec<u8>> {
        self.fetch(name).map(|(_, bytes)| bytes)
    }

    fn fetch(&self, name: &str) -> Result<(PathBuf, Vec<u8>)> {
        let input = self
            .rows
            .iter()
            .find(|input| input.name == name)
            .with_context(|| format!("{MANIFEST} has no row named {name}"))?;
        let cached = self.cache.join(&input.digest);
        if cached.is_file() {
            let bytes = input.verified(&cached)?;
            return Ok((cached, bytes));
        }
        let partial = self
            .cache
            .join(format!("{}.{}", input.digest, std::process::id()));
        download(&input.url, &partial)?;
        let bytes = input.verified(&partial).inspect_err(|_| {
            let _ = std::fs::remove_file(&partial);
        })?;
        std::fs::rename(&partial, &cached)
            .with_context(|| format!("caching {}", cached.display()))?;
        Ok((cached, bytes))
    }
}

impl Input {
    fn verified(&self, path: &Path) -> Result<Vec<u8>> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let actual = sha256::hex(&sha256::digest(&bytes));
        ensure!(
            actual == self.digest,
            "{} from {} does not match {MANIFEST}\n  recorded: {}\n  actual:   {actual}",
            path.display(),
            self.url,
            self.digest
        );
        Ok(bytes)
    }
}

fn parse(line: &str) -> Result<Input> {
    let fields: Vec<&str> = line.splitn(5, ' ').collect();
    let [name, digest, url, source, license] = fields.as_slice() else {
        bail!("{MANIFEST} row is not `name sha256 url source license`: {line}");
    };
    ensure!(
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{MANIFEST} gives {name} a malformed digest"
    );
    ensure!(
        url.starts_with("https://") && source.starts_with("https://") && !license.is_empty(),
        "{MANIFEST} needs an https URL, an https source and a license for {name}"
    );
    Ok(Input {
        name: (*name).to_owned(),
        digest: digest.to_ascii_lowercase(),
        url: (*url).to_owned(),
    })
}

fn download(url: &str, to: &Path) -> Result<()> {
    println!("[xtask] downloading {url}");
    let status = Command::new("curl")
        .args(["--fail", "--silent", "--show-error", "--location"])
        .args(["--proto", "=https", "--retry", "3", "--output"])
        .arg(to)
        .arg(url)
        .status()
        .context("running curl")?;
    ensure!(status.success(), "curl could not download {url}: {status}");
    Ok(())
}
