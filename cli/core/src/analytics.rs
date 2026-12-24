//! Anonymous product analytics on this machine (DIRASH-0097).
//!
//! The rules live here so that `dira`, which counts a command, and `dirad`,
//! which queues and sends, cannot disagree about when that is allowed. Every
//! field that leaves the machine is in [`dira_contract::analytics`], and
//! `docs/TELEMETRY.md` lists them for people.

use crate::Config;
use dira_contract::analytics::{AnalyticsArch, AnalyticsClient, AnalyticsOs};
use serde::{Deserialize, Serialize};

/// `[analytics]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalyticsKnobs {
    #[serde(default = "on")]
    pub enabled: bool,
}

fn on() -> bool {
    true
}

impl Default for AnalyticsKnobs {
    fn default() -> Self {
        Self { enabled: on() }
    }
}

/// Turns analytics off when it is `0`, `false`, `no` or `off`.
pub const ENV_ENABLED: &str = "DIRA_TELEMETRY_ENABLED";
/// The convention other tools share. Anything but `0` or `false` turns them off.
pub const ENV_DO_NOT_TRACK: &str = "DO_NOT_TRACK";

/// Shown once, in a terminal, before anything is counted.
pub const NOTICE: &str = "\
dira counts which of its commands are used, how long they take and whether they fail. It is
anonymous: no arguments, names, paths or repos, and no link to you or your account.
Turn it off with `dira config set analytics.enabled off`, or DO_NOT_TRACK=1. docs/TELEMETRY.md
lists everything that is sent.";

/// Why nothing is counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Off {
    Config,
    Env,
    DoNotTrack,
    /// A CI job, a headless run or a cloud agent: nobody is there to be told.
    Runner,
    /// Not a binary the release workflow built.
    DevBuild,
}

/// Whether anything turns analytics off for this process, against its real
/// environment.
pub fn off(config: &Config) -> Option<Off> {
    off_with(config, crate::env::non_blank, counted_build())
}

/// Whether this build may count at all.
///
/// A debug build can be told to behave like a release, for the tests. The
/// variable is not compiled into a release binary.
fn counted_build() -> bool {
    #[cfg(debug_assertions)]
    if crate::env::non_blank("DIRA_TEST_ANALYTICS").is_some() {
        return true;
    }
    crate::RELEASE_BUILD
}

/// [`off`] with everything it reads passed in.
pub fn off_with(
    config: &Config,
    var: impl Fn(&str) -> Option<String>,
    counted_build: bool,
) -> Option<Off> {
    // Set and not plainly "no": an odd value must not read as permission.
    let set = |k: &str| var(k).is_some_and(|v| crate::env::parse_bool(&v) != Some(false));
    if !counted_build {
        Some(Off::DevBuild)
    } else if !config.analytics.enabled {
        Some(Off::Config)
    } else if var(ENV_ENABLED).is_some_and(|v| crate::env::parse_bool(&v) != Some(true)) {
        Some(Off::Env)
    } else if set(ENV_DO_NOT_TRACK) {
        Some(Off::DoNotTrack)
    } else if set("CI")
        || set("GITHUB_ACTIONS")
        || set("DIRA_HEADLESS")
        || crate::runtime::detect_from(&var).is_some()
    {
        Some(Off::Runner)
    } else {
        None
    }
}

/// The part of a request that describes this build.
pub fn client() -> AnalyticsClient {
    AnalyticsClient {
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: match std::env::consts::OS {
            "macos" => AnalyticsOs::Macos,
            "linux" => AnalyticsOs::Linux,
            "windows" => AnalyticsOs::Windows,
            _ => AnalyticsOs::Other,
        },
        arch: match std::env::consts::ARCH {
            "aarch64" => AnalyticsArch::Aarch64,
            "x86_64" => AnalyticsArch::X86_64,
            _ => AnalyticsArch::Other,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(config: &Config, vars: &[(&str, &str)], build: bool) -> Option<Off> {
        off_with(
            config,
            |k| {
                vars.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.to_string())
            },
            build,
        )
    }

    #[test]
    fn every_opt_out_turns_analytics_off() {
        let on = Config::default();
        assert_eq!(check(&on, &[], true), None, "on by default");

        let mut config = Config::default();
        config.analytics.enabled = false;
        assert_eq!(check(&config, &[], true), Some(Off::Config));
        assert_eq!(check(&on, &[], false), Some(Off::DevBuild));
        for v in ["0", "false", "off", "no", "nonsense"] {
            assert_eq!(check(&on, &[(ENV_ENABLED, v)], true), Some(Off::Env), "{v}");
        }
        for v in ["1", "true", "yes", "anything"] {
            let got = check(&on, &[(ENV_DO_NOT_TRACK, v)], true);
            assert_eq!(got, Some(Off::DoNotTrack), "{v}");
        }
        for (k, v) in [
            ("CI", "true"),
            ("CI", "1"),
            ("CI", "woodpecker"),
            ("GITHUB_ACTIONS", "true"),
            ("DIRA_HEADLESS", "1"),
            ("DIRA_RUNTIME", "cursor-cloud"),
            ("CLAUDE_CODE_REMOTE", "true"),
        ] {
            assert_eq!(check(&on, &[(k, v)], true), Some(Off::Runner), "{k}={v}");
        }
    }

    /// No variable can turn on what the config, or another variable, turned off.
    #[test]
    fn nothing_overrides_an_opt_out() {
        let mut config = Config::default();
        config.analytics.enabled = false;
        assert!(check(&config, &[(ENV_ENABLED, "1")], true).is_some());
        let both = [(ENV_ENABLED, "1"), (ENV_DO_NOT_TRACK, "1")];
        assert!(check(&Config::default(), &both, true).is_some());
        assert!(check(&Config::default(), &[(ENV_ENABLED, "1")], false).is_some());
        // An explicit "no" to an opt-out is not an opt-out.
        let no = [(ENV_DO_NOT_TRACK, "0"), ("CI", "false")];
        assert_eq!(check(&Config::default(), &no, true), None);
    }
}
