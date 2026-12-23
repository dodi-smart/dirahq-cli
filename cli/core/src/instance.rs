//! The one name that decides which dira this process belongs to (DIRASH-0072).
//!
//! `DIRA_INSTANCE` names an instance. Everything two daemons could collide on is
//! derived from that name here and nowhere else: the config, data and cache
//! directories, the control endpoint, the keychain service, the launchd label,
//! the systemd unit, the scheduled task and the hook ingress port. Unset (or
//! `default`) is the ordinary install.
//!
//! Every derived name also carries [`GENERATION`]. An installed 0.x uses the
//! names without it, so a 1.x beside it touches none of its files or services.

/// Names the instance this process belongs to.
pub const ENV_INSTANCE: &str = "DIRA_INSTANCE";

/// The install generation, part of every derived name. 0.x had none.
const GENERATION: &str = "v1";

/// Long enough for `dev` or a ticket number, short enough that the macOS control
/// socket path stays under the ~104-byte `sun_path` limit (D-0008).
const MAX_NAME: usize = 16;

/// The name an unusable `DIRA_INSTANCE` resolves to. `_` is not allowed in a
/// real name, so this never matches an instance anyone can create. Falling back
/// to the default instance instead would point a mistyped dev copy at the real
/// store. `Config::load` refuses to start on such a name anyway.
const INVALID: &str = "_invalid";

/// The default instance's hook ingress port. 0.x listens on 8722.
const DEFAULT_HTTP_PORT: u16 = 8723;
/// Named instances get a port in `[NAMED_PORT_BASE, NAMED_PORT_BASE + NAMED_PORT_SPAN)`:
/// below the ephemeral range on every OS we ship for.
const NAMED_PORT_BASE: u16 = 20_000;
const NAMED_PORT_SPAN: u32 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    name: Option<String>,
}

impl Instance {
    /// The instance this process belongs to, from [`ENV_INSTANCE`].
    pub fn current() -> Self {
        Self::from_env().unwrap_or_else(|_| Self {
            name: Some(INVALID.to_string()),
        })
    }

    /// [`Self::current`], reporting an unusable name instead of quarantining it.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var_os(ENV_INSTANCE) {
            None => Ok(Self { name: None }),
            Some(raw) => Self::parse(&raw.to_string_lossy()),
        }
    }

    /// Blank and `default` are the default instance. Anything else must be a
    /// short lowercase slug, because it becomes part of file, service and pipe
    /// names that have no escaping of their own.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let name = raw.trim();
        if name.is_empty() || name == "default" {
            return Ok(Self { name: None });
        }
        let ok = name.len() <= MAX_NAME
            && !name.starts_with('-')
            && !name.ends_with('-')
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !ok {
            return Err(format!(
                "{ENV_INSTANCE} is `{name}`, but an instance name is 1 to {MAX_NAME} characters \
                 of a-z, 0-9 and `-`, not starting or ending with `-`"
            ));
        }
        Ok(Self {
            name: Some(name.to_string()),
        })
    }

    /// The name, or `None` for the default instance.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn is_default(&self) -> bool {
        self.name.is_none()
    }

    fn derive(&self, base: &str) -> String {
        match &self.name {
            None => format!("{base}-{GENERATION}"),
            Some(n) => format!("{base}-{GENERATION}-{n}"),
        }
    }

    /// The per-user directory name: `dira-v1`, `dira-v1-dev`.
    pub fn dir_name(&self) -> String {
        self.derive("dira")
    }

    pub fn keychain_service(&self) -> String {
        self.derive("sh.dirahq.dira")
    }

    pub fn launchd_label(&self) -> String {
        self.derive("sh.dirahq.dirad")
    }

    pub fn systemd_unit(&self) -> String {
        format!("{}.service", self.derive("dirad"))
    }

    /// The Windows scheduled task, and the HKCU Run value that stands in for it.
    pub fn task_name(&self) -> String {
        self.derive("DiraDaemon")
    }

    /// The daemon's log file stem where the service manager writes the log.
    pub fn log_stem(&self) -> String {
        self.derive("dirad")
    }

    /// The Windows pipe for `user`. The instance is set off with `.`, which
    /// neither part can contain, so instance `dev` of user `bob` and the default
    /// instance of a user called `dev-bob` get different pipes.
    pub fn pipe_name(&self, user: &str) -> String {
        match &self.name {
            None => format!(r"\\.\pipe\dira-{GENERATION}-{user}"),
            Some(n) => format!(r"\\.\pipe\dira-{GENERATION}.{n}-{user}"),
        }
    }

    /// Stable across processes and releases: the opencode plugin embeds it.
    pub fn http_port(&self) -> u16 {
        let Some(name) = &self.name else {
            return DEFAULT_HTTP_PORT;
        };
        // FNV-1a. `DefaultHasher` makes no promise between Rust releases.
        let hash = name.bytes().fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
        NAMED_PORT_BASE + (hash % NAMED_PORT_SPAN) as u16
    }

    /// Arguments a service manager must start `dirad` with. Arguments rather
    /// than an environment block, because a scheduled task cannot carry one. The
    /// default instance is named too: the service manager may hand `dirad` an
    /// environment with `DIRA_INSTANCE` set in it.
    pub fn daemon_args(&self) -> Vec<String> {
        let name = self.name.as_deref().unwrap_or("default");
        vec!["--instance".to_string(), name.to_string()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_name(i: &Instance) -> Vec<String> {
        vec![
            i.dir_name(),
            i.keychain_service(),
            i.launchd_label(),
            i.systemd_unit(),
            i.task_name(),
            i.pipe_name("bob"),
            i.http_port().to_string(),
        ]
    }

    #[test]
    fn two_instances_share_no_derived_name() {
        let names: Vec<_> = ["", "dev", "test-2"]
            .iter()
            .map(|n| every_name(&Instance::parse(n).unwrap()))
            .collect();
        for (i, a) in names.iter().enumerate() {
            for b in &names[i + 1..] {
                for (x, y) in a.iter().zip(b) {
                    assert_ne!(x, y);
                }
            }
        }
    }

    /// What 0.15 uses. A 1.x that matched any of these would take over a
    /// running 0.x install.
    #[test]
    fn the_default_instance_shares_nothing_with_0_x() {
        let i = Instance::parse("").unwrap();
        for (now, then) in every_name(&i).iter().zip([
            "dira",
            "sh.dirahq.dira",
            "sh.dirahq.dirad",
            "dirad.service",
            "DiraDaemon",
            r"\\.\pipe\dira-bob",
            "8722",
        ]) {
            assert_ne!(now, then);
        }
    }

    #[test]
    fn a_username_cannot_imitate_an_instance_pipe() {
        assert_ne!(
            Instance::parse("dev").unwrap().pipe_name("bob"),
            Instance::parse("").unwrap().pipe_name("dev-bob")
        );
    }

    #[test]
    fn unusable_names_are_refused_and_default_is_not_a_name() {
        for bad in [
            "Dev",
            "a/b",
            "../x",
            "-a",
            "a-",
            "a.b",
            "_invalid",
            "seventeen-letters",
        ] {
            assert!(Instance::parse(bad).is_err(), "{bad}");
        }
        for default in ["", "  ", "default"] {
            assert!(Instance::parse(default).unwrap().is_default());
        }
    }
}
