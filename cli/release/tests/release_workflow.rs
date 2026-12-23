//! The steps of `build-release.yml` that take a release off offer and put it back,
//! run as the workflow runs them, with stand-ins for `gh` and the signing tool.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn workflow() -> String {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.github/workflows/build-release.yml"
    );
    std::fs::read_to_string(path).unwrap()
}

/// The script of the step called `name`, without its indentation.
fn step_script(name: &str) -> String {
    let workflow = workflow();
    let mut lines = workflow
        .lines()
        .skip_while(|l| l.trim() != format!("- name: {name}"))
        .skip_while(|l| !l.trim().starts_with("run: "));
    let run = lines.next().expect("the step has a script");
    if run.trim() != "run: |" {
        return run.trim().trim_start_matches("run: ").to_string();
    }
    let indent = run.len() - run.trim_start().len();
    lines
        .take_while(|l| l.trim().is_empty() || l.len() - l.trim_start().len() > indent)
        .map(|l| l.get(indent + 2..).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run the step against a release with `assets`, or against a GitHub that fails.
/// Returns whether the step passed and which assets it deleted, in order.
fn withdraw(assets: Option<&[&str]>) -> (bool, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let view = match assets {
        Some(names) => format!("printf '%s\\n' {}", names.join(" ")),
        None => "echo 'HTTP 502' >&2; exit 1".to_string(),
    };
    let gh = dir.path().join("gh");
    let deleted = dir.path().join("deleted");
    let script = format!(
        "#!/bin/sh\ncase \"$2\" in\nview) {view} ;;\ndelete-asset) echo \"$4\" >> '{}' ;;\nesac\n",
        deleted.display()
    );
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let status = Command::new("bash")
        .args(["-e", "-c"])
        .arg(step_script("Delete the manifest, then its signatures"))
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .env("TAG", "v1.0.0")
        .env("GITHUB_REPOSITORY", "owner/repo")
        .status()
        .unwrap();
    let deleted = std::fs::read_to_string(deleted).unwrap_or_default();
    (
        status.success(),
        deleted.lines().map(str::to_string).collect(),
    )
}

/// The manifest goes first: without it nothing offers the release.
#[test]
fn a_release_loses_its_manifest_and_then_its_signatures() {
    let assets = [
        "dira-v1.0.0-universal-apple-darwin.tar.gz",
        "release-manifest.json",
        "release-manifest.sig",
    ];
    let (passed, deleted) = withdraw(Some(&assets));
    assert!(passed);
    assert_eq!(deleted, ["release-manifest.json", "release-manifest.sig"]);
}

#[test]
fn a_release_without_a_manifest_needs_nothing() {
    let (passed, deleted) = withdraw(Some(&["checksums.txt"]));
    assert!(passed);
    assert!(deleted.is_empty());
}

/// The archives are replaced after this step, so passing without having deleted
/// anything would leave the old manifest on offer over new files.
#[test]
fn a_failed_github_call_fails_the_step() {
    let (passed, _) = withdraw(None);
    assert!(!passed);
}

/// Run the scripts of the signing job in a directory that holds the archive the
/// build job made, for a release whose copy of it holds `on_release`. Returns
/// what was published, in order.
fn sign(on_release: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let tool = |path: &str, script: &str| {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let archive = "dira-v1.0.0-x86_64-unknown-linux-musl.tar.gz";
    std::fs::create_dir(dir.path().join("built")).unwrap();
    std::fs::write(dir.path().join("built").join(archive), "built").unwrap();
    tool(
        "bin/gh",
        &format!(
            "case \"$2\" in\ndownload) printf %s '{on_release}' > release/{archive} ;;\n\
             upload) basename \"$4\" >> published ;;\nesac\n"
        ),
    );
    // Signs and checks one archive the way the real tool does all five. That the
    // tool itself refuses a swapped archive is tested in src/sign.rs.
    tool(
        "target/release/dira-release",
        &format!(
            "cd \"$3\"\ncase \"$1\" in\nsign) cksum < {archive} > release-manifest.json; \
             : > release-manifest.sig ;;\n\
             verify) [ \"$(cksum < {archive})\" = \"$(cat release-manifest.json)\" ] ;;\nesac\n"
        ),
    );
    for step in [
        "Sign",
        "Verify as a client does, then publish the manifest last",
    ] {
        let status = Command::new("bash")
            .args(["-e", "-c"])
            .arg(step_script(step))
            .current_dir(dir.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", dir.path().join("bin").display()),
            )
            .env("TAG", "v1.0.0")
            .env("VERSION", "1.0.0")
            .env("GITHUB_REPOSITORY", "owner/repo")
            .status()
            .unwrap();
        if !status.success() {
            break;
        }
    }
    std::fs::read_to_string(dir.path().join("published"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn the_manifest_is_published_after_its_signatures() {
    assert_eq!(
        sign("built"),
        ["release-manifest.sig", "release-manifest.json"]
    );
}

/// Whoever can write to the release could replace an archive between the build
/// and the signature.
#[test]
fn an_archive_swapped_on_the_release_is_never_put_on_offer() {
    assert_eq!(sign("swapped"), [""; 0]);
}

/// `resolve` refuses a commit that was never merged. A job that checked out the tag
/// after that would take whatever the tag points at by then, and `install.sh` goes on
/// the release from such a job.
#[test]
fn every_job_works_on_the_commit_that_was_checked() {
    let workflow = workflow();
    let mut checkouts = workflow.split("uses: actions/checkout@").skip(1);
    let resolve = checkouts.next().expect("resolve checks the history out");
    assert!(resolve.contains("merge-base --is-ancestor"));
    let refs: Vec<_> = checkouts
        .map(|step| step.split("- name:").next().unwrap())
        .map(|step| step.lines().find_map(|l| l.trim().strip_prefix("ref: ")))
        .collect();
    assert!(!refs.is_empty());
    for checked_out in refs {
        assert_eq!(checked_out, Some("${{ needs.resolve.outputs.sha }}"));
    }
}
