//! The dira skill: a `SKILL.md` that teaches a coding agent to use `dira`
//! (DIRASH-0100).
//!
//! Two copies reach every harness dira wires. Claude Code reads its own
//! directory, and the others read `~/.agents/skills`. A copy carries a checksum
//! of itself, so dira can tell its own file from one the person changed or wrote,
//! and only ever replaces or removes its own.

use anyhow::{bail, Context, Result};
use dira_core::instance::Instance;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const TEMPLATE: &str = include_str!("../templates/dira-skill.md");
const SLOT: &str = "{{CHECKSUM}}";
const MARK: &str = "dira-checksum: \"";

/// The file this build writes.
fn content() -> String {
    let sum = hex::encode(Sha256::digest(TEMPLATE));
    TEMPLATE.replace(SLOT, &sum)
}

/// Whether `text` is a copy some dira wrote and nobody changed since.
fn is_ours(text: &str) -> bool {
    let Some(start) = text.find(MARK).map(|i| i + MARK.len()) else {
        return false;
    };
    let Some(sum) = text.get(start..start + 64) else {
        return false;
    };
    let blank = format!("{}{SLOT}{}", &text[..start], &text[start + 64..]);
    hex::encode(Sha256::digest(blank)) == sum
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Missing,
    Current,
    /// Written by another version of dira.
    Outdated,
    /// Changed by the person, or not dira's at all.
    NotOurs,
}

/// One place a harness looks for skills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Copy {
    /// Who reads it, for people.
    pub readers: String,
    pub path: PathBuf,
    pub state: State,
}

fn state_of(path: &Path) -> State {
    // Behind a link the file belongs to whoever made the link.
    let linked = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_symlink());
    if linked(path) || path.parent().is_some_and(linked) {
        return State::NotOurs;
    }
    match std::fs::read_to_string(path) {
        Ok(text) if text == content() => State::Current,
        Ok(text) if is_ours(&text) => State::Outdated,
        Ok(_) => State::NotOurs,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::Missing,
        Err(_) => State::NotOurs,
    }
}

/// Where Claude Code's skills and everybody else's are.
fn paths(home: &Path, claude_config: Option<&Path>) -> (PathBuf, PathBuf) {
    let file = |dir: PathBuf| dir.join("skills").join("dira").join("SKILL.md");
    let claude = claude_config.map_or(home.join(".claude"), Path::to_path_buf);
    (file(claude), file(home.join(".agents")))
}

/// The copies for `harnesses` (canonical ids).
fn copies_in(home: &Path, claude_config: Option<&Path>, harnesses: &[&str]) -> Vec<Copy> {
    let (claude, shared) = paths(home, claude_config);
    let mut out = Vec::new();
    if harnesses.contains(&"claude") {
        out.push(Copy {
            readers: "Claude Code".into(),
            state: state_of(&claude),
            path: claude,
        });
    }
    let others: Vec<&str> = crate::onboard::detect::HARNESSES
        .iter()
        .filter(|h| h.id != "claude" && harnesses.contains(&h.id))
        .map(|h| h.label)
        .collect();
    if !others.is_empty() {
        out.push(Copy {
            readers: others.join(", "),
            state: state_of(&shared),
            path: shared,
        });
    }
    out
}

pub(crate) fn copies(harnesses: &[&str]) -> Vec<Copy> {
    let Ok(home) = dira_core::config::home_dir() else {
        return Vec::new();
    };
    let claude = dira_core::env::non_blank(crate::init::ENV_CLAUDE_CONFIG_DIR).map(PathBuf::from);
    copies_in(&home, claude.as_deref(), harnesses)
}

/// Write or update one copy. The caller has checked that it may.
fn write(path: &Path) -> Result<()> {
    let dir = path.parent().context("no directory for the skill")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    // Renamed into place, so an agent starting right now never reads half of it.
    let tmp = dir.join(format!(".SKILL.md.{}", std::process::id()));
    std::fs::write(&tmp, content())
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
        .with_context(|| format!("write {}", path.display()))
}

/// Bring `copies` up to date and say what happened to each.
pub(crate) fn install(copies: &[Copy]) -> Result<Vec<String>> {
    if let Some(name) = Instance::current().name() {
        bail!(
            "instance `{name}` does not install the skill, because it is shared with the default \
             instance"
        );
    }
    let mut out = Vec::new();
    for c in copies {
        let path = c.path.display();
        out.push(match c.state {
            State::Current => format!("{path} is current"),
            State::NotOurs => format!("{path} was changed or is not dira's, so it was left alone"),
            State::Missing | State::Outdated => {
                write(&c.path)?;
                let done = if c.state == State::Missing {
                    "wrote"
                } else {
                    "updated"
                };
                format!("{done} {path} ({})", c.readers)
            }
        });
    }
    Ok(out)
}

/// Remove dira's own copies and say what happened to each.
fn remove(copies: &[Copy]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for c in copies {
        let path = c.path.display();
        match c.state {
            State::Missing => {}
            State::NotOurs => {
                out.push(format!("kept {path}: it was changed, or is not dira's"));
            }
            State::Current | State::Outdated => {
                std::fs::remove_file(&c.path).with_context(|| format!("remove {path}"))?;
                // Only if nothing else is in it.
                if let Some(dir) = c.path.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
                out.push(format!("removed {path}"));
            }
        }
    }
    Ok(out)
}

/// Every harness dira knows, present or not.
fn everywhere() -> Vec<Copy> {
    let all: Vec<&str> = crate::onboard::detect::HARNESSES
        .iter()
        .map(|h| h.id)
        .collect();
    copies(&all)
}

/// `dira skill install`: for the harnesses on this machine.
pub(crate) fn install_cmd() -> Result<()> {
    let home = dira_core::config::home_dir()?;
    let present: Vec<&str> = crate::onboard::detect::harnesses(&home)
        .iter()
        .filter(|h| h.present())
        .map(|h| h.probe.id)
        .collect();
    if present.is_empty() {
        bail!("no coding agent found on this machine, so there is nowhere to put the skill");
    }
    for line in install(&copies(&present))? {
        println!("{line}");
    }
    Ok(())
}

/// `dira skill remove`, which uninstalling runs too.
pub(crate) fn remove_cmd() -> Result<()> {
    if let Some(name) = Instance::current().name() {
        bail!("the skill belongs to the default instance, not to `{name}`");
    }
    let lines = remove(&everywhere())?;
    if lines.is_empty() {
        println!("the dira skill is not installed");
    }
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

/// After an update: bring copies that exist up to this version. Never adds one.
pub(crate) fn refresh_after_update() {
    let stale: Vec<Copy> = everywhere()
        .into_iter()
        .filter(|c| c.state == State::Outdated)
        .collect();
    if let Ok(lines) = install(&stale) {
        for line in lines {
            println!("{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &[&str] = &["claude", "codex", "gemini", "cursor", "opencode", "grok"];

    /// The front matter has what the skill format asks for, and nothing in the
    /// file is left to fill in.
    #[test]
    fn the_skill_is_a_valid_skill_file() {
        let text = content();
        let front = text.strip_prefix("---\n").unwrap();
        let (front, body) = front.split_once("\n---\n").unwrap();
        assert!(front.contains("\nname: dira\n") || front.starts_with("name: dira\n"));
        let description = front
            .lines()
            .find_map(|l| l.strip_prefix("description: "))
            .unwrap();
        assert!(description.len() <= 1024, "{}", description.len());
        // Unquoted YAML: a colon and a space would start a mapping.
        assert!(!description.contains(": "), "{description}");
        assert!(!text.contains("{{"));
        assert!(!body.trim().is_empty());
    }

    #[test]
    fn a_copy_is_written_once_updated_and_removed() {
        let home = tempfile::tempdir().unwrap();
        let read = || copies_in(home.path(), None, ALL);
        assert_eq!(read().len(), 2, "one for Claude Code, one for the rest");
        install(&read()).unwrap();
        assert!(read().iter().all(|c| c.state == State::Current));
        assert!(home.path().join(".claude/skills/dira/SKILL.md").is_file());
        assert!(home.path().join(".agents/skills/dira/SKILL.md").is_file());

        // Another version's file: its own checksum still fits it.
        let other = format!("{TEMPLATE}\nOlder text.\n");
        let sum = hex::encode(Sha256::digest(&other));
        std::fs::write(&read()[0].path, other.replace(SLOT, &sum)).unwrap();
        assert_eq!(read()[0].state, State::Outdated);
        install(&read()).unwrap();
        assert_eq!(read()[0].state, State::Current);

        remove(&read()).unwrap();
        assert!(read().iter().all(|c| c.state == State::Missing));
        assert!(!home.path().join(".claude/skills/dira").exists());
        assert!(home.path().join(".claude/skills").exists());
    }

    /// What the person wrote or changed is neither replaced nor removed.
    #[test]
    fn a_copy_that_is_not_ours_is_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let read = || copies_in(home.path(), None, &["claude"]);
        install(&read()).unwrap();
        let path = read()[0].path.clone();
        for text in [
            content().replace("Prefer `--json`", "Never use `--json`"),
            "---\nname: dira\n---\nmine\n".to_string(),
            format!("{MARK}short"),
        ] {
            std::fs::write(&path, &text).unwrap();
            assert_eq!(read()[0].state, State::NotOurs);
            install(&read()).unwrap();
            remove(&read()).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_skill_is_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let theirs = home.path().join("dotfiles/dira");
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("SKILL.md"), content()).unwrap();
        std::fs::create_dir_all(home.path().join(".claude/skills")).unwrap();
        std::os::unix::fs::symlink(&theirs, home.path().join(".claude/skills/dira")).unwrap();
        let copies = copies_in(home.path(), None, &["claude"]);
        assert_eq!(copies[0].state, State::NotOurs);
        remove(&copies).unwrap();
        assert!(theirs.join("SKILL.md").exists());
    }

    #[test]
    fn each_harness_gets_the_copy_it_reads() {
        let home = Path::new("/h");
        let names = |ids: &[&str]| -> Vec<String> {
            copies_in(home, None, ids)
                .into_iter()
                .map(|c| c.readers)
                .collect()
        };
        assert_eq!(names(&["claude"]), ["Claude Code"]);
        assert_eq!(names(&["gemini", "codex"]), ["Codex CLI, Gemini CLI"]);
        assert!(names(&[]).is_empty());
        let moved = copies_in(home, Some(Path::new("/c")), &["claude"]);
        assert_eq!(moved[0].path, Path::new("/c/skills/dira/SKILL.md"));
    }
}
