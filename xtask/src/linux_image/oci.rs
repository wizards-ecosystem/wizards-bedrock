use anyhow::Result;

use super::archive;
use super::tree::Tree;
use crate::sha256;

const MEDIA: &str = "application/vnd.oci.image";
const COMMAND: &str = r#"["/bin/sh","-c","echo $GREETING from pid $$ on $(uname -m)"]"#;

pub(crate) fn install(root: &mut Tree, directory: &str) -> Result<()> {
    let mut layer = Tree::new();
    layer.copy_from(root, "bin/busybox")?;
    layer.copy_from(root, "lib/ld-musl-x86_64.so.1")?;
    for applet in ["sh", "uname"] {
        layer.symlink(&format!("bin/{applet}"), "busybox");
    }
    let layer = archive::write_tar(&layer)?;
    let layer_digest = sha256::hex(&sha256::digest(&layer));
    let layer_bytes = layer.len();
    let mut store = |blob: Vec<u8>| {
        let digest = sha256::hex(&sha256::digest(&blob));
        root.file(&format!("{directory}/blobs/sha256/{digest}"), 0o644, blob);
        digest
    };
    store(layer);

    let config = format!(
        r#"{{"architecture":"amd64","os":"linux","config":{{"Env":["PATH=/bin","GREETING=hello"],"Cmd":{COMMAND}}},"rootfs":{{"type":"layers","diff_ids":["sha256:{layer_digest}"]}}}}"#
    );
    let config_bytes = config.len();
    let config_digest = store(config.into_bytes());
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"{MEDIA}.manifest.v1+json","config":{{"mediaType":"{MEDIA}.config.v1+json","digest":"sha256:{config_digest}","size":{config_bytes}}},"layers":[{{"mediaType":"{MEDIA}.layer.v1.tar","digest":"sha256:{layer_digest}","size":{layer_bytes}}}]}}"#
    );
    let manifest_bytes = manifest.len();
    let manifest_digest = store(manifest.into_bytes());
    let index = format!(
        r#"{{"schemaVersion":2,"mediaType":"{MEDIA}.index.v1+json","manifests":[{{"mediaType":"{MEDIA}.manifest.v1+json","digest":"sha256:{manifest_digest}","size":{manifest_bytes},"platform":{{"architecture":"amd64","os":"linux"}}}}]}}"#
    );
    root.file(&format!("{directory}/index.json"), 0o644, index);
    root.file(
        &format!("{directory}/oci-layout"),
        0o644,
        r#"{"imageLayoutVersion":"1.0.0"}"#,
    );
    Ok(())
}
