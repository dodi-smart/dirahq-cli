//! Target detection, artifact download, sha256 verification, and extraction.
//!
//! Mirrors `install.sh`'s equivalent functions (`detect_target`,
//! `_sha256_hex`/`_extract_expected_digest`/`verify_checksum`, and the `tar
//! -xzf` + presence/non-empty asserts) so the two implementations are easy to
//! cross-check by eye. See that file for the target-triple table and the
//! reasoning behind each check.

use super::resolve::AssetRef;
use super::retry::{self, Attempt};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use std::time::Duration;

/// Detect this host's release target triple.
///
/// `DIRA_TARGET` overrides detection entirely — the same env var
/// `install.sh` honors via `--target`/`DIRA_TARGET`, useful for testing and
/// for the rare host `uname` misdetects.
///
/// Darwin always resolves to `universal-apple-darwin` regardless of arch:
/// the release ships a `lipo` fat binary covering Apple Silicon and Intel
/// from one artifact, so there is deliberately no Rosetta check and no
/// Intel-Mac branch here (see the production-distribution plan's §A1).
pub fn detect_target() -> Result<String> {
    if let Ok(t) = std::env::var("DIRA_TARGET") {
        if !t.is_empty() {
            return Ok(t);
        }
    }
    detect_target_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn detect_target_for(os: &str, arch: &str) -> Result<String> {
    match os {
        "macos" => Ok("universal-apple-darwin".to_string()),
        "linux" => {
            let a = match arch {
                "x86_64" => "x86_64",
                "aarch64" => "aarch64",
                other => anyhow::bail!(
                    "unsupported Linux architecture: {other} (supported: x86_64, aarch64)"
                ),
            };
            Ok(format!("{a}-unknown-linux-musl"))
        }
        "windows" => {
            let a = match arch {
                "x86_64" => "x86_64",
                "aarch64" => "aarch64",
                other => anyhow::bail!(
                    "unsupported Windows architecture: {other} (supported: x86_64, aarch64)"
                ),
            };
            Ok(format!("{a}-pc-windows-msvc"))
        }
        other => anyhow::bail!(
            "unsupported OS: {other} (supported targets: x86_64-unknown-linux-musl, \
             aarch64-unknown-linux-musl, universal-apple-darwin, x86_64-pc-windows-msvc, \
             aarch64-pc-windows-msvc)"
        ),
    }
}

/// `User-Agent` header value. api.github.com rejects requests with none.
fn user_agent() -> String {
    format!("dira/{}", env!("CARGO_PKG_VERSION"))
}

/// Ceiling on a declared `Content-Length` before [`fetch_once`] refuses to
/// even start reading the body.
///
/// `fetch_once` buffers the whole response into memory, and nothing else
/// bounds its size once the status check passes — wall clock was the
/// only limit (at 1Gbps and the old 120s total-request timeout, ~15GB into
/// RAM), and even the corrected inactivity timeout ([`retry::READ_TIMEOUT`])
/// bounds a *stall*, not an implausibly large but steadily-streaming body.
/// The largest artifact this project has ever published is ~20MB; 200MB is
/// 10x headroom over that — enough for legitimate growth without coming
/// anywhere near "unbounded".
///
/// A response with **no** `Content-Length` at all is not refused up front:
/// GitHub's release CDN always sends one for these assets, so a missing header
/// is a proxy quirk, not evidence of an oversized artifact. Its body is counted
/// as it arrives instead.
const MAX_ARTIFACT_BYTES: u64 = 200 * 1024 * 1024;

/// The same ceiling for the manifest and its signatures, which are about 10 KB per
/// signing key.
const MAX_SMALL_BYTES: u64 = 1024 * 1024;

/// Fatal message for a declared `Content-Length` over `cap`.
fn oversized_content_length_message(url: &str, declared: u64, cap: u64) -> String {
    format!(
        "download failed: {url} declared a Content-Length of {declared} bytes, over the \
         {cap}-byte cap for this file — refusing to buffer it into memory"
    )
}

/// Download `asset` to `dest`. Redirect-following is `reqwest`'s default and
/// matters here: GitHub 302s an unauthenticated asset URL to
/// `objects.githubusercontent.com`.
///
/// Retries transport failures, timeouts, 5xx and 429 on a bounded ladder — see
/// [`retry`] for the policy and for why a 4xx (notably the 404 below) is never
/// retried. A single mid-stream abort on a lossy link used to fail the whole
/// update; the installers have always retried (`install.ps1`, `install.sh`'s
/// `curl --retry 3`) and this closes the gap.
///
/// A declared `Content-Length` over [`MAX_ARTIFACT_BYTES`] is fatal and never
/// retried — see that constant's doc.
pub async fn download(http: &reqwest::Client, asset: &AssetRef, dest: &Path) -> Result<()> {
    download_with(http, asset, dest, retry::Policy::download()).await
}

/// Download one of the release's small text files into memory, with a budget sized
/// to it (see [`retry::Policy::checksum`]).
pub async fn download_small(http: &reqwest::Client, asset: &AssetRef) -> Result<Vec<u8>> {
    let policy = retry::Policy::checksum();
    retry::with_retry(policy, "download", asset.url(), || {
        fetch_once(http, asset, policy.timeout, MAX_SMALL_BYTES)
    })
    .await
}

async fn download_with(
    http: &reqwest::Client,
    asset: &AssetRef,
    dest: &Path,
    policy: retry::Policy,
) -> Result<()> {
    let bytes = retry::with_retry(policy, "download", asset.url(), || {
        fetch_once(http, asset, policy.timeout, MAX_ARTIFACT_BYTES)
    })
    .await?;
    // Outside the retried unit: a full disk is not a network problem.
    std::fs::write(dest, &bytes).with_context(|| format!("write {}", dest.display()))
}

/// One attempt: request, status check, body read. Every failure is classified
/// here so the retry loop only has to decide whether to wait.
async fn fetch_once(
    http: &reqwest::Client,
    asset: &AssetRef,
    timeout: Duration,
    cap: u64,
) -> std::result::Result<Vec<u8>, Attempt> {
    let url = asset.url();
    let mut req = http
        .get(url)
        .timeout(timeout)
        .header(reqwest::header::USER_AGENT, user_agent());
    if asset.is_authenticated() {
        req = req
            .header(reqwest::header::ACCEPT, "application/octet-stream")
            .header("X-GitHub-Api-Version", "2022-11-28");
    }

    let mut resp = req
        .send()
        .await
        .map_err(|e| Attempt::from_transport(e, format!("GET {url}")))?;

    let status = resp.status();
    if !status.is_success() {
        // 404 keeps its bespoke message: it is by far the most likely
        // deterministic failure here and "asset not found on that release"
        // says more than the status alone.
        let err = if status == reqwest::StatusCode::NOT_FOUND {
            anyhow::anyhow!("download failed: {url} returned 404 (asset not found on that release)")
        } else {
            anyhow::anyhow!("download failed: {url} returned {status}")
        };
        return Err(Attempt::new(
            retry::classify_status(status),
            err,
            retry::parse_retry_after(resp.headers()),
        ));
    }

    // Refuse an implausibly large declared body before ever reading it — see
    // `MAX_ARTIFACT_BYTES`'s doc. Deterministic: the server isn't going to
    // declare a smaller length on the next attempt, so this is fatal, not
    // retried.
    if let Some(declared) = resp.content_length() {
        if declared > cap {
            return Err(Attempt::Fatal(anyhow::anyhow!(
                oversized_content_length_message(url, declared, cap)
            )));
        }
    }

    // The observed failure lands here: the body starts arriving and the stream
    // dies part-way through. Counted as it arrives, because a response does not
    // have to declare its length.
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| Attempt::from_transport(e, format!("read response body for {url}")))?
    {
        if (body.len() + chunk.len()) as u64 > cap {
            return Err(Attempt::Fatal(anyhow::anyhow!(
                "download failed: {url} sent more than the {cap}-byte cap for this file — \
                 refusing to buffer it into memory"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Hash `path` and compare against `expected_hex` (case-insensitive).
pub fn verify_sha256(path: &Path, expected_hex: &str) -> Result<()> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    // sha2 0.11 (digest 0.11) dropped the `io::Write` impl on hashers, so the
    // release archive is streamed through a fixed buffer rather than
    // `io::copy`-ed into the hasher — still constant-memory over the file.
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .with_context(|| format!("hash {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_hex) {
        anyhow::bail!(
            "checksum mismatch for {}: expected {expected_hex}, got {actual} — download is \
             corrupt or tampered, aborting",
            path.display()
        );
    }
    Ok(())
}

/// Extract `archive` (flat root — `dira`/`dirad` (or `dira.exe`/`dirad.exe`
/// on windows) with no leading directory, per
/// `taiki-e/upload-rust-binary-action`'s `leading-dir: false` default) into
/// `dest_dir`, then assert both binaries exist and are non-empty — catches a
/// packaging-action layout change with a clear message instead of a
/// confusing later failure. The actual unpacking is platform-specific (see
/// [`extract_impl`]); this wrapper owns the dest-dir setup and the
/// post-extract assertion shared by both.
pub fn extract(archive: &Path, dest_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dest_dir)
        .with_context(|| format!("create extraction dir {}", dest_dir.display()))?;

    extract_impl(archive, dest_dir)?;

    for name in [dira_ipc::DIRA_BIN, dira_ipc::DIRAD_BIN] {
        let p = dest_dir.join(name);
        let meta = std::fs::metadata(&p).with_context(|| {
            format!(
                "downloaded archive is missing '{name}' at its root — packaging layout may have \
                 changed"
            )
        })?;
        if meta.len() == 0 {
            anyhow::bail!("downloaded '{name}' binary is empty");
        }
    }
    Ok(())
}

/// Unix: shells out to `tar -xzf` rather than depending on the `tar`/`flate2`
/// crates: neither is in `Cargo.lock` today (unlike `sha2`/`hex`/`semver`),
/// so pulling them in would be genuinely new dependency weight for one
/// extraction step, and `tar` is already a hard requirement of `install.sh`
/// — present on every macOS (bsdtar) and Linux (GNU/busybox) target we ship.
#[cfg(unix)]
fn extract_impl(archive: &Path, dest_dir: &Path) -> Result<()> {
    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(dest_dir)
        .status()
        .context(
            "failed to spawn `tar` — it is required to extract release archives and should be \
             on PATH on every macOS or Linux system",
        )?;
    if !status.success() {
        anyhow::bail!("tar -xzf {} failed ({status})", archive.display());
    }
    Ok(())
}

/// Windows: release assets are `.zip` (D-0010 — no guaranteed `tar`/`gzip` on
/// Windows, and `Expand-Archive` is PowerShell, not something `dira update`
/// can shell out to the way `install.sh` shells out to `tar`). Extracted via
/// the `zip` crate (already a `cfg(windows)` dependency staged for this —
/// deflate-only, no encryption/zstd support needed since the updater only
/// ever reads archives our own release workflow produced).
///
/// Deliberately restrictive about what it writes: only entries whose name is
/// *exactly* [`dira_ipc::DIRA_BIN`] or [`dira_ipc::DIRAD_BIN`] are extracted,
/// and any entry name containing a path separator is skipped outright — a
/// zip-slip guard. `/` is the zip spec's own separator and `\` is what
/// Windows itself treats as one, so both are checked regardless of which
/// tool built the archive; this guarantees extraction can never escape
/// `dest_dir` even against a maliciously crafted archive, even though in
/// practice we only ever expect two flat-root entries here.
#[cfg(windows)]
fn extract_impl(archive: &Path, dest_dir: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)
        .with_context(|| format!("open {} for extraction", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file)
        .with_context(|| format!("read {} as a zip archive", archive.display()))?;

    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .with_context(|| format!("read entry {i} of {}", archive.display()))?;
        if !entry.is_file() {
            continue;
        }
        // A name that does not decode cannot be one of ours, so skip it.
        let Ok(name) = entry.name().map(|n| n.to_string()) else {
            continue;
        };
        // zip-slip guard: skip anything that isn't a bare file name.
        if name.contains('/') || name.contains('\\') {
            continue;
        }
        if name != dira_ipc::DIRA_BIN && name != dira_ipc::DIRAD_BIN {
            continue;
        }
        let dest = dest_dir.join(&name);
        let mut out =
            std::fs::File::create(&dest).with_context(|| format!("create {}", dest.display()))?;
        std::io::copy(&mut entry, &mut out)
            .with_context(|| format!("extract {name} to {}", dest.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{scripted_server, Reply};
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    // --- download retry -----------------------------------------------------

    /// A 200 declaring a `Content-Length` over [`MAX_ARTIFACT_BYTES`], with no
    /// body — the size cap must fire before any read is attempted.
    fn oversized() -> Reply {
        Reply::DeclaredLength(MAX_ARTIFACT_BYTES + 1)
    }

    /// The production loop on a millisecond ladder, so these tests assert the
    /// real control flow without adding seconds of sleeping to the suite.
    fn fast_policy(attempts: u32) -> retry::Policy {
        retry::Policy {
            attempts,
            backoff: dira_core::sync::Backoff {
                seed: Duration::from_millis(1),
                max: Duration::from_millis(4),
            },
            timeout: Duration::from_secs(5),
        }
    }

    /// Returns the `TempDir` alongside the result: dropping it removes the
    /// directory, so a panicking assertion still cleans up.
    async fn run_download(
        script: Vec<Reply>,
        attempts: u32,
    ) -> (Result<()>, usize, PathBuf, tempfile::TempDir) {
        let (base, hits) = scripted_server(script).await;
        let url = format!("{base}/artifact.zip");
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("artifact.zip");
        let http = dira_core::httpclient::builder().build().unwrap();
        let out = download_with(&http, &AssetRef::Url(url), &dest, fast_policy(attempts)).await;
        (out, hits.load(Ordering::SeqCst), dest, dir)
    }

    /// The reported incident, deterministically: one mid-stream abort followed
    /// by a good response. Before the retry loop this failed the whole update.
    #[tokio::test]
    async fn a_truncated_body_is_retried_and_the_next_attempt_succeeds() {
        let (out, hits, dest, _dir) =
            run_download(vec![Reply::Truncated, Reply::Body("payload-bytes")], 4).await;
        out.expect("transient abort should be retried");
        assert_eq!(hits, 2, "should have taken exactly one retry");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "payload-bytes");
    }

    /// A missing asset is deterministic: fail immediately with the bespoke
    /// message, and above all do not spend the retry budget on it.
    #[tokio::test]
    async fn a_404_fails_on_the_first_attempt() {
        let (out, hits, _, _dir) = run_download(vec![Reply::Status(404, "")], 4).await;
        let err = out.expect_err("404 must fail");
        assert!(
            format!("{err:#}").contains("asset not found on that release"),
            "404 should keep its bespoke message, got: {err:#}"
        );
        assert_eq!(hits, 1, "a 404 must not be retried");
    }

    #[tokio::test]
    async fn a_non_404_client_error_also_fails_on_the_first_attempt() {
        let (out, hits, _, _dir) = run_download(vec![Reply::Status(403, "")], 4).await;
        out.expect_err("403 must fail");
        assert_eq!(hits, 1, "a 4xx must not be retried");
    }

    #[tokio::test]
    async fn server_errors_are_retried_until_one_succeeds() {
        let (out, hits, dest, _dir) = run_download(
            vec![
                Reply::Status(500, ""),
                Reply::Status(503, ""),
                Reply::Body("ok"),
            ],
            4,
        )
        .await;
        out.expect("5xx should be retried");
        assert_eq!(hits, 3);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "ok");
    }

    /// The budget is bounded: a server that is simply down fails, and does so
    /// after exactly `attempts` tries rather than looping forever.
    #[tokio::test]
    async fn retries_are_bounded_and_the_final_error_says_so() {
        let (out, hits, _, _dir) = run_download(vec![Reply::Status(503, "")], 3).await;
        let err = out.expect_err("a permanently failing server must still fail");
        assert_eq!(hits, 3, "should stop at the attempt budget");
        assert!(
            format!("{err:#}").contains("after 3 attempts"),
            "the final error should report the budget, got: {err:#}"
        );
    }

    /// A 429's `Retry-After` is honoured in place of the ladder — and capped,
    /// so a huge value can't wedge an interactive command (the cap itself is
    /// unit-tested in `retry`; here we only prove the header reaches it).
    #[tokio::test]
    async fn a_429_is_retried_and_honours_retry_after() {
        let started = std::time::Instant::now();
        let (out, hits, _, _dir) = run_download(
            vec![
                Reply::Status(429, "Retry-After: 9999\r\n"),
                Reply::Body("x"),
            ],
            4,
        )
        .await;
        out.expect("429 should be retried");
        assert_eq!(hits, 2);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a huge Retry-After must be capped, not slept through"
        );
    }

    // --- MAX_ARTIFACT_BYTES size cap -----------------------------------------

    /// The regression this exists to prevent: nothing bounded `resp.bytes()`
    /// except wall clock. An implausible declared length must fail before a
    /// single body byte is read, and it must not burn the retry budget on a
    /// server that will say the same implausible thing every time.
    #[tokio::test]
    async fn an_oversized_declared_length_is_fatal_and_not_retried() {
        let (out, hits, _, _dir) = run_download(vec![oversized()], 4).await;
        let err = out.expect_err("an implausible declared length must fail");
        assert!(
            format!("{err:#}").contains("Content-Length"),
            "error should name the offending header, got: {err:#}"
        );
        assert!(
            format!("{err:#}").contains(&MAX_ARTIFACT_BYTES.to_string()),
            "error should state the cap, got: {err:#}"
        );
        assert_eq!(hits, 1, "an oversized declared length must not be retried");
    }

    /// GitHub's release CDN always sends `Content-Length`, but the cap must
    /// not brick a path that goes through something that doesn't (a proxy
    /// quirk) — a missing header makes no claim about size, so it must pass.
    #[tokio::test]
    async fn a_missing_content_length_is_not_rejected_by_the_size_cap() {
        let (out, hits, dest, _dir) =
            run_download(vec![Reply::NoContentLength("payload-bytes")], 4).await;
        out.expect("a response with no declared length must not be rejected by the size cap");
        assert_eq!(hits, 1);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "payload-bytes");
    }

    /// The cap holds for what arrives, not only for what is announced. The signed
    /// manifest is read this way before any signature has been checked.
    #[tokio::test]
    async fn a_body_past_the_cap_is_fatal_even_when_no_length_was_declared() {
        let body = "x".repeat(MAX_SMALL_BYTES as usize + 1);
        let script = vec![Reply::NoContentLength(Box::leak(body.into_boxed_str()))];
        let (base, hits) = scripted_server(script).await;
        let http = dira_core::httpclient::builder().build().unwrap();
        let err = download_small(&http, &AssetRef::Url(format!("{base}/manifest")))
            .await
            .expect_err("a body over the cap must fail");
        assert!(
            format!("{err:#}").contains(&MAX_SMALL_BYTES.to_string()),
            "error should state the cap, got: {err:#}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "retrying cannot help");
    }

    // --- detect_target ------------------------------------------------------

    #[test]
    fn detect_target_darwin_is_always_universal_regardless_of_arch() {
        assert_eq!(
            detect_target_for("macos", "x86_64").unwrap(),
            "universal-apple-darwin"
        );
        assert_eq!(
            detect_target_for("macos", "aarch64").unwrap(),
            "universal-apple-darwin"
        );
    }

    #[test]
    fn detect_target_linux_maps_known_arches() {
        assert_eq!(
            detect_target_for("linux", "x86_64").unwrap(),
            "x86_64-unknown-linux-musl"
        );
        assert_eq!(
            detect_target_for("linux", "aarch64").unwrap(),
            "aarch64-unknown-linux-musl"
        );
    }

    #[test]
    fn detect_target_rejects_unsupported_linux_arch() {
        assert!(detect_target_for("linux", "riscv64").is_err());
    }

    #[test]
    fn detect_target_windows_maps_known_arches() {
        assert_eq!(
            detect_target_for("windows", "x86_64").unwrap(),
            "x86_64-pc-windows-msvc"
        );
        assert_eq!(
            detect_target_for("windows", "aarch64").unwrap(),
            "aarch64-pc-windows-msvc"
        );
    }

    #[test]
    fn detect_target_rejects_unsupported_windows_arch() {
        assert!(detect_target_for("windows", "riscv64").is_err());
    }

    #[test]
    fn detect_target_rejects_unsupported_os() {
        assert!(detect_target_for("plan9", "x86_64").is_err());
    }

    #[test]
    fn dira_target_env_overrides_detection() {
        let _guard = super::super::test_env_lock();
        std::env::set_var("DIRA_TARGET", "custom-target-triple");
        let t = detect_target().unwrap();
        std::env::remove_var("DIRA_TARGET");
        assert_eq!(t, "custom-target-triple");
    }

    // --- verify_sha256 --------------------------------------------------------

    #[test]
    fn verify_sha256_accepts_the_correct_digest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        std::fs::write(&path, b"hello world").unwrap();
        // sha256("hello world")
        let expected = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
        verify_sha256(&path, expected).unwrap();
        // Case-insensitive.
        verify_sha256(&path, &expected.to_ascii_uppercase()).unwrap();
    }

    /// Release archives are megabytes, so hashing spans many reads of the
    /// 64 KiB buffer — the loop that replaced `io::copy` when sha2 0.11 dropped
    /// the hasher's `io::Write` impl. A payload that is neither buffer-aligned
    /// nor single-read catches an off-by-one in the `&buf[..read]` slicing that
    /// the 11-byte cases above cannot. Digest computed out-of-band (`shasum`).
    #[test]
    fn verify_sha256_hashes_a_payload_spanning_many_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        let data: Vec<u8> = (0..200_000u32)
            .map(|i| ((i * 7 + 11) % 251) as u8)
            .collect();
        std::fs::write(&path, &data).unwrap();
        verify_sha256(
            &path,
            "d3d6f9698b1b5f12224df555b0704c17f0c4feb6485b49105d4dd99df343660c",
        )
        .unwrap();
    }

    #[test]
    fn verify_sha256_rejects_a_mismatched_digest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        std::fs::write(&path, b"hello world").unwrap();
        let wrong = "0000000000000000000000000000000000000000000000000000000000000";
        assert!(verify_sha256(&path, wrong).is_err());
    }

    // --- extract (unix: real .tar.gz fixtures via `tar`) ------------------

    #[cfg(unix)]
    fn build_tarball(dir: &Path, entries: &[(&str, &[u8])]) -> std::path::PathBuf {
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        for (name, content) in entries {
            std::fs::write(root.join(name), content).unwrap();
        }
        let tarball = dir.join("archive.tar.gz");
        let status = std::process::Command::new("tar")
            .arg("-czf")
            .arg(&tarball)
            .arg("-C")
            .arg(&root)
            .args(entries.iter().map(|(n, _)| *n))
            .status()
            .expect("spawn tar to build the test fixture archive");
        assert!(
            status.success(),
            "building the test archive with tar failed"
        );
        tarball
    }

    #[cfg(unix)]
    #[test]
    fn extract_flat_archive_with_both_binaries_succeeds() {
        // Spawns `tar`, resolved via PATH — see `test_env_lock`.
        let _guard = super::super::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let tarball = build_tarball(
            dir.path(),
            &[
                (dira_ipc::DIRA_BIN, b"fake-dira"),
                (dira_ipc::DIRAD_BIN, b"fake-dirad"),
            ],
        );
        let dest = dir.path().join("out");
        extract(&tarball, &dest).unwrap();
        assert_eq!(
            std::fs::read(dest.join(dira_ipc::DIRA_BIN)).unwrap(),
            b"fake-dira"
        );
        assert_eq!(
            std::fs::read(dest.join(dira_ipc::DIRAD_BIN)).unwrap(),
            b"fake-dirad"
        );
    }

    #[cfg(unix)]
    #[test]
    fn extract_missing_dirad_gives_a_clear_error() {
        // Spawns `tar`, resolved via PATH — see `test_env_lock`.
        let _guard = super::super::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let tarball = build_tarball(dir.path(), &[(dira_ipc::DIRA_BIN, b"fake-dira")]);
        let dest = dir.path().join("out");
        let err = extract(&tarball, &dest).unwrap_err();
        assert!(err.to_string().contains("dirad"), "error was: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn extract_empty_binary_is_rejected() {
        // Spawns `tar`, resolved via PATH — see `test_env_lock`.
        let _guard = super::super::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let tarball = build_tarball(
            dir.path(),
            &[
                (dira_ipc::DIRA_BIN, b""),
                (dira_ipc::DIRAD_BIN, b"fake-dirad"),
            ],
        );
        let dest = dir.path().join("out");
        let err = extract(&tarball, &dest).unwrap_err();
        assert!(err.to_string().contains("empty"), "error was: {err}");
    }

    // --- extract (windows: real .zip fixtures via the `zip` crate) --------

    /// Builds a real zip in memory with the `zip` crate — the same
    /// `cfg(windows)` dependency `extract_impl` uses, so this exercises the
    /// real read path rather than a hand-rolled byte layout. Confirms both
    /// expected binaries land, and that a zip-slip-shaped nested entry is
    /// silently skipped rather than escaping `dest_dir`.
    #[cfg(windows)]
    #[test]
    fn extract_windows_zip_extracts_only_the_named_binaries_and_skips_nested_paths() {
        use std::io::{Cursor, Write as _};

        let dir = tempfile::tempdir().unwrap();
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(dira_ipc::DIRA_BIN, options).unwrap();
        zip.write_all(b"fake-dira").unwrap();
        zip.start_file(dira_ipc::DIRAD_BIN, options).unwrap();
        zip.write_all(b"fake-dirad").unwrap();
        // A zip-slip attempt: must be skipped, never extracted anywhere.
        zip.start_file("nested/evil.txt", options).unwrap();
        zip.write_all(b"should never be written").unwrap();
        let cursor = zip.finish().unwrap();

        let archive_path = dir.path().join("archive.zip");
        std::fs::write(&archive_path, cursor.into_inner()).unwrap();

        let dest = dir.path().join("out");
        extract(&archive_path, &dest).unwrap();
        assert_eq!(
            std::fs::read(dest.join(dira_ipc::DIRA_BIN)).unwrap(),
            b"fake-dira"
        );
        assert_eq!(
            std::fs::read(dest.join(dira_ipc::DIRAD_BIN)).unwrap(),
            b"fake-dirad"
        );
        assert!(!dest.join("nested").exists());
        assert!(!dest.join("evil.txt").exists());
    }

    #[cfg(windows)]
    #[test]
    fn extract_windows_zip_missing_dirad_gives_a_clear_error() {
        use std::io::{Cursor, Write as _};

        let dir = tempfile::tempdir().unwrap();
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(dira_ipc::DIRA_BIN, options).unwrap();
        zip.write_all(b"fake-dira").unwrap();
        let cursor = zip.finish().unwrap();

        let archive_path = dir.path().join("archive.zip");
        std::fs::write(&archive_path, cursor.into_inner()).unwrap();

        let dest = dir.path().join("out");
        let err = extract(&archive_path, &dest).unwrap_err();
        assert!(err.to_string().contains("dirad"), "error was: {err}");
    }
}
