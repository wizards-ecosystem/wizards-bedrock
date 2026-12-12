use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::json::{JsonValue, parse_json};
use crate::paths::Paths;

const PIN: &str = "tools/verus/VERSION";

pub(crate) fn verify(paths: &Paths) -> Result<()> {
    let pin = std::fs::read_to_string(paths.root().join(PIN))
        .with_context(|| format!("reading {PIN}"))?;
    let pinned = |key: &str| {
        pin.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
            .with_context(|| format!("{PIN} has no {key} line"))
    };
    let (verus, vstd) = (pinned("verus")?, pinned("vstd")?);

    let lock =
        std::fs::read_to_string(paths.root().join("Cargo.lock")).context("reading Cargo.lock")?;
    ensure!(
        lock.contains(&format!("name = \"vstd\"\nversion = \"{vstd}\"\n")),
        "Cargo.lock does not lock vstd {vstd}, which {PIN} pins"
    );
    let output = Command::new("verus")
        .arg("--version")
        .output()
        .context("could not run verus; put the pinned Verus build on PATH")?;
    let report = String::from_utf8_lossy(&output.stdout);
    let reported = report
        .lines()
        .find_map(|line| line.trim().strip_prefix("Version: "));
    ensure!(
        reported == Some(verus),
        "verus reports version {reported:?}, but {PIN} pins {verus}"
    );

    println!("[xtask] verify: Verus {verus} over every crate with verify = true");
    let roots = proof_roots(paths)?;
    println!("[xtask] verify: {}", roots.join(", "));
    let mut args = vec!["verus", "verify", "--locked"];
    for name in &roots {
        args.extend(["--package", name]);
    }
    // Roots only: vstd is checked with `--is-vstd`, which `--no-cheating` refuses.
    args.extend([
        "--fwd-verus-args-to",
        "roots",
        "--",
        "--no-cheating",
        "--no-external-by-default",
    ]);
    let status = Command::new(env!("CARGO"))
        .current_dir(paths.root())
        .env("CARGO_TARGET_DIR", paths.target_dir())
        .args(&args)
        .status()
        .context("could not run cargo verus; put cargo-verus on PATH")?;
    ensure!(
        status.success(),
        "verification failed ({status}); rerun one crate with \
         `cargo verus verify -p CRATE -- --no-external-by-default --expand-errors`"
    );
    println!("[xtask] verify passed");
    Ok(())
}

// Plain rustc consumers cannot implement the ghost members of a verified dependency's traits.
fn proof_roots(paths: &Paths) -> Result<Vec<String>> {
    let output = Command::new(env!("CARGO"))
        .current_dir(paths.root())
        .args(["metadata", "--format-version=1", "--no-deps", "--locked"])
        .output()
        .context("reading workspace verification settings")?;
    ensure!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let JsonValue::Object(mut workspace) = parse_json(&output.stdout, "Cargo metadata")? else {
        bail!("missing Cargo workspace");
    };
    let Some(JsonValue::Array(packages)) = workspace.remove("packages") else {
        bail!("missing Cargo packages");
    };
    let mut roots = Vec::new();
    for package in packages {
        let JsonValue::Object(mut package) = package else {
            bail!("invalid Cargo package")
        };
        let Some(JsonValue::String(name)) = package.remove("name") else {
            bail!("unnamed Cargo package")
        };
        let Some(JsonValue::Object(metadata)) = package.get("metadata") else {
            continue;
        };
        match metadata.get("verus") {
            None => {}
            Some(JsonValue::Object(config)) => match config.get("verify") {
                Some(JsonValue::Bool(true)) => roots.push(name),
                Some(JsonValue::Bool(false)) => {}
                _ => bail!("invalid Verus verify setting for {name}"),
            },
            Some(_) => bail!("invalid Verus configuration for {name}"),
        }
    }
    ensure!(!roots.is_empty(), "no Verus roots in Cargo metadata");
    Ok(roots)
}
