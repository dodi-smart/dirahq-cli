//! `dira repo add`: the repo half of `dira onboard`, for one repo.
//!
//! Both go through [`crate::onboard::steps::cloud_repo`] and [`register`], so
//! there is one way a repo is set up.

use crate::client;
use crate::onboard::prompt::Approved;
use crate::onboard::{detect, steps, Options, StepOutcome};
use anyhow::{bail, Context, Result};
use dira_core::protocol::{Request, Response};
use dira_core::Config;
use std::path::Path;

pub(crate) async fn add(config: &Config, path: Option<&Path>, print: bool) -> Result<()> {
    let start = match path {
        Some(p) => {
            dunce::canonicalize(p).with_context(|| format!("no such directory: {}", p.display()))?
        }
        None => std::env::current_dir().context("resolve the current directory")?,
    };
    let Some(root) = dira_core::project::toplevel(&start) else {
        bail!("{} is not in a git repository", start.display());
    };
    let state = detect::State::for_repo(&root);
    let opts = Options::default();
    if print {
        println!("dira repo add would:");
        println!("  · tell the daemon about {}", root.display());
        println!("  · {}", steps::cloud_plan(&state, &opts).describe());
        println!("\nNothing was changed.");
        return Ok(());
    }
    let wired = steps::cloud_repo(&steps::SystemApplier, &state, &opts, &mut Approved).await;
    println!("{}", wired.message());
    match register(config, &root).await {
        Ok(repo) => println!("the daemon tracks {repo}"),
        Err(e) => println!("{e}"),
    }
    if matches!(wired, StepOutcome::Failed(_)) {
        return Err(crate::Exit::failed(1).into());
    }
    if matches!(wired, StepOutcome::Done(_)) {
        println!("commit .dira/, .claude/settings.json and .cursor/hooks.json");
    }
    Ok(())
}

/// Tell the daemon about the repo at `root`, so that it is watched before the
/// first session in it. Returns the repo's name, or why that did not happen,
/// which is never a failure: the first session does the same.
pub(crate) async fn register(config: &Config, root: &Path) -> std::result::Result<String, String> {
    let request = Request::ZavetSync {
        cwd: Some(root.display().to_string()),
        repo: None,
    };
    match client::send(&config.socket_path, &request).await {
        Ok(Response::ZavetSync(view)) => Ok(view.repo),
        Ok(Response::Error { message }) => Err(format!(
            "the daemon could not add the repo yet ({message}); your first session in it does"
        )),
        _ => Err("the daemon is not running; your first session in the repo adds it".into()),
    }
}
