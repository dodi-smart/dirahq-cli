//! `dira-release`: make a release key, sign a release, check a signed one.
//! See docs/release-signing.md. Not shipped to users.

use anyhow::{bail, Context, Result};
use dira_release::sign::{build_manifest, sign_release, verify_release, SecretKey};
use dira_release::{TrustedKeys, MANIFEST_NAME, TARGETS};
use std::path::Path;

const USAGE: &str = "\
dira-release keygen <new-dir>          make a key; writes the two secrets into <new-dir>
dira-release sign <version> <dir>      sign the archives in <dir>
dira-release manifest <version> <dir> <target>
                                       unsigned manifest for one archive (local testing)
dira-release verify <version> <dir>    check a downloaded release against the pinned keys

`sign` reads the key from RELEASE_ED25519_KEY and RELEASE_SLH_DSA_KEY, and an
optional second one from RELEASE_ED25519_KEY_NEXT and RELEASE_SLH_DSA_KEY_NEXT.";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["keygen", dir] => keygen(Path::new(dir)),
        ["sign", version, dir] => {
            let keys = keys_from_env()?;
            sign_release(
                Path::new(dir),
                version,
                &TARGETS,
                &keys.iter().collect::<Vec<_>>(),
                &TrustedKeys::pinned(),
            )?;
            for k in &keys {
                let id = k.public().id();
                if TrustedKeys::pinned().contains(&k.public()) {
                    println!("signed {version} with key {id}");
                } else {
                    println!("did not use key {id}: it is not pinned at this tag");
                }
            }
            Ok(())
        }
        ["manifest", version, dir, target] => {
            let manifest = build_manifest(Path::new(dir), version, &[target])?;
            std::fs::write(Path::new(dir).join(MANIFEST_NAME), manifest)?;
            Ok(())
        }
        ["verify", version, dir] => {
            let m = verify_release(Path::new(dir), version, &TrustedKeys::pinned())?;
            println!(
                "{} is signed; {} archives match",
                m.version(),
                m.artifacts().len()
            );
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

fn keys_from_env() -> Result<Vec<SecretKey>> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let mut keys = Vec::new();
    for suffix in ["", "_NEXT"] {
        let (ed, slh) = (
            format!("RELEASE_ED25519_KEY{suffix}"),
            format!("RELEASE_SLH_DSA_KEY{suffix}"),
        );
        match (var(&ed), var(&slh)) {
            (Some(e), Some(s)) => keys.push(SecretKey::from_base64(&e, &s)?),
            (None, None) if suffix == "_NEXT" => {}
            (None, None) => bail!("{ed} and {slh} are not set, so this release cannot be signed"),
            _ => bail!("{ed} and {slh} must be set together"),
        }
    }
    Ok(keys)
}

/// The secrets go to files and never to the terminal, whose scrollback outlives
/// the command. The directory must be new, so no existing key is overwritten.
fn keygen(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    builder
        .create(dir)
        .with_context(|| format!("create {} (it must not exist yet)", dir.display()))?;
    let key = SecretKey::generate();
    let (ed, slh) = key.to_base64();
    std::fs::write(dir.join("RELEASE_ED25519_KEY"), ed)?;
    std::fs::write(dir.join("RELEASE_SLH_DSA_KEY"), slh)?;
    println!("secrets written to {}", dir.display());
    println!(
        "key {}; add this to cli/release/keys/trusted.json:\n{}",
        key.public().id(),
        serde_json::to_string_pretty(&key.public())?
    );
    Ok(())
}
