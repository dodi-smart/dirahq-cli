---
id: DIRASH-0098
title: "`dira login` opens only a page on the chosen cloud, and never replaces a key that is in use"
status: active
guards:
  - cli/dira/src/login.rs
  - cli/dira/src/browser.rs
checks:
  - every way a login can end :: cargo test -p dira --bin dira login::tests
  - no page elsewhere is ever shown :: cargo test -p dira --bin dira an_approval_page_somewhere_else
  - a login that lost a race keeps the winner's key :: cargo test -p dira --bin dira a_login_that_lost_a_race
  - scripts, the secret and Ctrl-C with the real binary :: cargo test -p dira --test login_e2e
origin: recorded
verified: false
---

## Decision

`dira login` runs the browser login of DIRASH-0078. `dira device link --code` and runner tokens stay.

- **The page must be on the cloud's own origin**, by scheme, host and port. Otherwise the login ends
  and names both addresses. The page is neither opened nor printed.
- **The URL and the code are always printed.** The browser is opened as well when it would reach the
  person: not over SSH, and not on Linux without a display. `BROWSER` is respected.
- **A wait survives a cloud that is away.** Network errors, 5xx, 404 and unreadable answers while
  polling are tried again until the login expires. The finish is sent up to four times, unchanged.
- **After the approval it is not interrupted.** Ctrl-C ends the wait only.
- **A linked device is left alone.** Before a key is replaced for `key_in_use`, and before the result
  is stored, the link is read again. Two logins at once end in one working link.
- **Exit codes:** 0 linked, 1 not linked, 130 cancelled. `--json` prints one object a line and names
  the failure in `error`.

## Why

The cloud's answer decides which page opens. A wrong or hostile answer must not turn `dira login`
into a way to open any page, or a `file:` or `javascript:` address.

With two logins on one machine both use the same key. The second is refused with `key_in_use`, and
answering that with a new key would break the link the first one just made.

## Rejected

- **Following the page to another host.** A cloud behind a proxy can name one, but dira cannot tell
  that from an attack. The message says which `cloud_url` to set.
- **Showing the page and only not opening it.** The person would open it.

## Agent directives

- Never put a `deviceCode` in a message, an error, a log or a URL.
- Print text from the cloud only through `plain` or a check like `user_code`.
