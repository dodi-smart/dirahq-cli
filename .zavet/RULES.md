# Standing rules

Curated directives distilled from decisions. Every line here is injected into
agent context at session start. Keep it short and non-negotiable.

- Never hand-edit generated contract artifacts (`contract/*.schema.json`,
  `contract/testdata/signing-vector.json`). Run `just contract`.
- Never bump `[workspace.package].version` by hand. Releases are
  semantic-release's job.
- Every commit uses a conventional `type(scope): subject` with a mandatory
  scope, and is DCO signed off (`-s`).
- Nothing content-bearing (prompts, diffs, bodies, messages) may cross the
  attestation wire. Only metadata may cross it. See D-0001.
- Never open an installed binary for writing. Stage beside it and `rename`
  onto it (on Windows: rename the running exe aside first), or you get
  `ETXTBSY` in production and green tests. See D-0003.
- Linux artifacts are static musl; macOS is one universal binary; Windows is
  two MSVC zip legs. Never add an arch branch on Darwin, a libc probe, or a
  Windows case to install.sh. Windows installs go through install.ps1.
  See D-0002/D-0010.
- Never create the Windows control pipe without its explicit security descriptor
  (user-only DACL + medium integrity label). Set it in `bind` **and** in the
  accept loop, or connection #2 silently loses it. Never report
  `ERROR_ACCESS_DENIED` as "daemon not running". See D-0016.
- `dira doctor` diagnoses and never acts: no `--fix`, and a check whose inputs
  are missing reports `skip`, never `fail`. Exit codes 0/1/2 are a contract.
  See DIRASH-0022.
- The capture probe's session id is minted by the daemon under the reserved
  `dira-probe-` prefix and admitted only while its arm is live; every `Store`
  read filters that prefix, and the daemon never spawns the hook child. A
  child it forked would inherit an elevated token and certify the very bug the
  probe exists to catch. See DIRASH-0023.
- `dira onboard` steps never abort the run (`StepOutcome`, not `?`), and its
  detection pass never writes or spawns anything that writes. `--print` must
  leave the filesystem byte-identical. See DIRASH-0029.
- Knowledge content and harness telemetry are never in onboarding's plan unless
  the person named them (`--knowledge`, `--otel`), and never implied by device
  linking or billing. Changing what `full` transmits changes
  `KNOWLEDGE_DISCLOSURE` in the same commit. See DIRASH-0030/0099.
- One backoff ladder: `dira_core::sync::Backoff`. Never re-add a local
  seed/double/cap; attempt budgets stay with the caller. See DIRASH-0031.
- A record's `first_commit`/`created_at`/`source_session` are repaired as a
  unit and only ever earlier, with attribution read from the `artifacts` row
  for the introducing commit. Never from the session doing the repair. See
  DIRASH-0032.
- Nothing enters `repo_dirs` unless the directory demonstrably belongs to the
  repo it is filed under, and `register_repo_dir` stays I/O-free.
  See DIRASH-0027.
- A headless run (`DIRA_HEADLESS`, or `GITHUB_ACTIONS=true`) never reports a
  human signal: the `dira hook` shim withholds those and forwards the rest.
  Never infer presence from the cloud runtime id. See DIRASH-0047.
- Letopis surfaces answer simply for anyone, keep the detail open below the
  answer and put everything in the MCP (suite principle, dirahq-cloud D-0090).
  Human-facing output opens with at most four figures or sentences a
  non-technical reader can act on, words first; breakdowns follow the answer,
  never above it, and are trimmed by audience, not folded away. Absent data is
  written as words, never `0`.
- Every local name (directory, socket, port, service, keychain entry) comes from
  `dira_core::instance::Instance`. Never spell one out, and never touch one
  without the `v1`: it belongs to an installed 0.x. See DIRASH-0072.
- The release manifest is uploaded last, and `dira_release::verify` is the only
  way to read one. `--auto` never crosses a major version. Never generate, print
  or commit a production signing key. See DIRASH-0073.
- Only a binary built with `DIRA_RELEASE_BUILD` replaces an install. Set it in
  the release workflow and nowhere else. See DIRASH-0074.
- A device→cloud request goes through `dirad::cloud::Gate`, to a route from
  `dira_contract::routes`. Only a typed `SyncAck` moves a cursor, and only
  `cloud::set_aside` may step past a batch: never on a 404, a 410 or another
  cloud. See DIRASH-0079.
- The anonymous analytics request is the one exception: never signed, never
  through the gate or its client, and no field made from a repo, path, person or
  device. A new field changes `docs/TELEMETRY.md` too. See DIRASH-0097.
- Never show, log or put in a URL a login's `deviceCode`, and never open or print
  a page that is not on the configured cloud's origin. See DIRASH-0098.
- Sign and verify only through `dira_core::signing`, both halves, under the
  purpose's own context. Never hold a lock across a keychain call. See
  DIRASH-0077 and DIRASH-0086.
- Harness telemetry is reduced by the allowlist in `otel::decode::KEPT` before it
  is stored, never goes to the cloud, and is never written to disk or logged
  unreduced. Never deduplicate it by `request_id`. See DIRASH-0090/0092/0094.
