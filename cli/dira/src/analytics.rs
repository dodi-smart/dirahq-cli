//! Count this command for the anonymous analytics (DIRASH-0097).
//!
//! Only what a person typed in a terminal counts, and only after they were told
//! once. The daemon keeps the queue; this hands it one event within
//! [`BUDGET`], after the command's own output, and never says anything went
//! wrong.

use crate::client;
use dira_contract::analytics::{
    AnalyticsCommand, AnalyticsKind, AnalyticsOutcome, MAX_DURATION_MS,
};
use dira_core::analytics::{off, Off, NOTICE};
use dira_core::protocol::Request;
use dira_core::Config;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const BUDGET: Duration = Duration::from_millis(100);

/// Exists once the person was told.
fn told_path(config: &Config) -> PathBuf {
    let dir = config.db_path.parent().unwrap_or(Path::new("."));
    dir.join("analytics-told")
}

/// Whether to show [`NOTICE`] now. Only `dira onboard` asks, to put it in the
/// plan.
pub(crate) fn notice_due(config: &Config) -> bool {
    off(config).is_none() && !told_path(config).exists()
}

/// Remember that the person was told. `false` when that cannot be remembered,
/// and then nothing is counted. Before dira has a data directory there is no
/// daemon to count either.
pub(crate) fn mark_told(config: &Config) -> bool {
    std::fs::write(told_path(config), "").is_ok()
}

/// What to do after a command.
#[derive(Debug, PartialEq)]
enum Step {
    Nothing,
    /// Show the notice. This command is not counted.
    Tell,
    Count,
    /// Something here opts out: what the daemon still holds goes too.
    Forget,
}

fn step(off: Option<Off>, told: bool, terminal: bool) -> Step {
    match (off, told, terminal) {
        (Some(_), false, _) | (None, _, false) => Step::Nothing,
        (Some(_), true, _) => Step::Forget,
        (None, false, true) => Step::Tell,
        (None, true, true) => Step::Count,
    }
}

/// Called once, after the command is done and has printed everything.
pub(crate) async fn finish(command: Option<AnalyticsCommand>, started: Instant, worked: bool) {
    let took = started.elapsed();
    let Some(command) = command else { return };
    // Read again: the command may have been the opt-out.
    let Ok(config) = Config::load() else { return };
    let request = match step(
        off(&config),
        told_path(&config).exists(),
        std::io::stderr().is_terminal(),
    ) {
        Step::Nothing => return,
        Step::Tell => {
            if mark_told(&config) {
                eprintln!("\n{NOTICE}");
            }
            return;
        }
        Step::Count => Request::Analytics {
            event: AnalyticsKind::Command {
                command,
                outcome: if worked {
                    AnalyticsOutcome::Ok
                } else {
                    AnalyticsOutcome::Failed
                },
                duration_ms: took.as_millis().min(MAX_DURATION_MS.into()) as u32,
            },
        },
        Step::Forget => Request::AnalyticsForget,
    };
    let send = client::send_with_budget(&config.socket_path, &request, BUDGET);
    let _ = tokio::time::timeout(BUDGET, send).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Told once before anything is counted, and never counted without a person.
    #[test]
    fn a_command_counts_only_after_the_person_was_told() {
        assert_eq!(step(None, false, true), Step::Tell);
        assert_eq!(step(None, true, true), Step::Count);
        assert_eq!(step(None, false, false), Step::Nothing);
        assert_eq!(step(None, true, false), Step::Nothing);
        for off in [
            Off::Config,
            Off::Env,
            Off::DoNotTrack,
            Off::Runner,
            Off::DevBuild,
        ] {
            for terminal in [true, false] {
                assert_eq!(step(Some(off), false, terminal), Step::Nothing);
                assert_eq!(step(Some(off), true, terminal), Step::Forget);
            }
        }
    }
}
