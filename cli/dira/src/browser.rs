//! Open a page in the person's browser, or say that there is none.

use std::process::{Command, Stdio};

/// How to open `url` here, or `None` when a browser would not reach the person.
///
/// `BROWSER` is the convention `gh`, Python and `xdg-open` share.
fn command(url: &str, os: &str, var: impl Fn(&str) -> Option<String>) -> Option<Vec<String>> {
    // Over SSH the browser would open on the other machine.
    if var("SSH_CONNECTION").is_some() || var("SSH_TTY").is_some() {
        return None;
    }
    if let Some(program) = var("BROWSER") {
        return Some(vec![program, url.into()]);
    }
    match os {
        "macos" => Some(vec!["open".into(), url.into()]),
        // Not `cmd /c start`: `cmd` reads `&` in a URL as its own.
        "windows" => Some(vec![
            "rundll32".into(),
            "url.dll,FileProtocolHandler".into(),
            url.into(),
        ]),
        _ if var("DISPLAY").is_some() || var("WAYLAND_DISPLAY").is_some() => {
            Some(vec!["xdg-open".into(), url.into()])
        }
        _ => None,
    }
}

/// Start the browser on `url`. `false` when there is none to start.
///
/// The caller has checked that `url` is on the cloud the person chose.
pub(crate) fn open(url: &str) -> bool {
    let Some(argv) = command(url, std::env::consts::OS, dira_core::env::non_blank) else {
        return false;
    };
    let child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(mut child) => {
            // Some openers stay until the browser closes.
            std::thread::spawn(move || child.wait());
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://app.dirahq.sh/device?code=WDJB-MJHT";

    fn with(os: &str, vars: &[(&str, &str)]) -> Option<Vec<String>> {
        command(URL, os, |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn the_browser_opens_only_where_the_person_can_see_it() {
        assert_eq!(with("macos", &[]).unwrap(), ["open", URL]);
        assert_eq!(with("linux", &[("DISPLAY", ":0")]).unwrap()[0], "xdg-open");
        assert_eq!(with("linux", &[]), None, "no desktop");
        for os in ["macos", "linux", "windows"] {
            let ssh = [("SSH_CONNECTION", "x"), ("DISPLAY", ":10")];
            assert_eq!(with(os, &ssh), None, "{os} over SSH");
            assert_eq!(with(os, &[("BROWSER", "/b")]).unwrap(), ["/b", URL]);
        }
        // The URL is one argument, never part of a command line a shell reads.
        assert_eq!(with("windows", &[]).unwrap()[2], URL);
    }
}
