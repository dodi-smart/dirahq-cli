//! Dira wire contract — the single source of truth for everything that crosses
//! the device → cloud boundary.
//!
//! These types are authored once here (the daemon is the producer) and the cloud
//! generates its TypeScript types + Zod validators from the emitted JSON Schema
//! (`just contract`). Never hand-write a struct on the cloud side that mirrors
//! one of these — generate it.
//!
//! ## Invariants
//! - Every envelope carries a `schemaVersion`; evolution within a major version
//!   is **additive**: new optional fields only. The contract restarted at 1.0.0
//!   with new routes, keys and ids, and shares nothing with the 0.x contract
//!   (DIRASH-0076). A receiver never derives a rule from a minor version.
//! - An optional field the producer did not measure is omitted, never
//!   zero-filled.
//! - Every signed envelope also names the cloud's `generation` it is meant for.
//!   A cloud refuses any other with `wrong_generation` and stores nothing.
//! - [`signing`] has the key and signature layout, [`routes`] the routes and
//!   what each status means, [`device`] the claim and the browser login.
//! - [`analytics`] is the one request that is anonymous: no signature, no device,
//!   no generation.
//! - Capture is **policy-free**: there is no money, rate, or currency field
//!   anywhere in this contract. Billing is resolved late, in the cloud.
//! - **Metadata only**: there is deliberately no field for prompt text, file
//!   contents, or diffs. The absence is the privacy guarantee. The single
//!   audited exception is the knowledge channel's consent-gated content tier
//!   ([`KnowledgeBatch`]): `bodyMd` / trailer `value` fields exist on the wire
//!   but are populated only when BOTH the producer knob and the workspace have
//!   explicitly opted in — and they are pinned by an explicit allowlist in the
//!   `wire_contract_carries_no_content_fields` test, so nothing else can ever
//!   join them silently.

pub mod analytics;
pub mod catalogue;
pub mod device;
pub mod routes;
pub mod signing;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The current wire schema version. Bump the major when making a breaking change;
/// the cloud rejects unknown majors.
pub const SCHEMA_VERSION: &str = "1.0.0";

/// A signed batch as it travels over the wire to `POST /api/device/v1/ingest`.
///
/// The signature is computed over the canonical-JSON (RFC 8785) encoding of
/// `payload` only, so it verifies independently of how the envelope is framed.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    /// Semver of this contract.
    pub schema_version: String,
    /// The [`ServerMeta::generation`] this is meant for.
    pub generation: String,
    /// The device that produced and signed this batch. The cloud chose the id;
    /// it is opaque.
    pub device_id: String,
    /// The attestation batch being attested to.
    pub payload: AttestationBatch,
    /// Over `JCS(payload)`, context `dira/v1/batch` (see [`signing`]).
    pub sig: String,
}

/// The unit of sync: a collection of settled facts captured locally.
///
/// Idempotent by `batchId`; append-only — corrections are *new* batches that
/// supersede, never mutations of a synced one.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AttestationBatch {
    /// ULID; the idempotency key for ingest.
    pub batch_id: String,
    /// The producing device (matches the envelope).
    pub device_id: String,
    /// RFC 3339 timestamp the batch was assembled.
    pub generated_at: String,
    /// This batch's position in the device's chain, starting at 0 for each
    /// [`Self::chain_epoch`]. It advances only when a batch is acknowledged.
    ///
    /// So the same `seq` can arrive twice when an answer was lost: with the same
    /// `batchId`, or with another one because new activity joined the window
    /// meanwhile. Neither is a fork. Every record is an upsert, so the receiver
    /// takes both, and the next batch chains to one of them.
    ///
    /// It **is** a fork when two different batches at one `seq` each get their
    /// own successor: a later batch whose `prevBatchHash` is the hash of the one,
    /// and another whose is the hash of the other. A single device follows one
    /// line, so this means a copied device key (or a restored copy of the
    /// device). The receiver keeps every record, accepts the batches and flags
    /// the device. It never refuses silently.
    pub seq: u64,
    /// Lowercase hex SHA-256 of the RFC 8785 (JCS) encoding of the
    /// previous acknowledged batch's payload in this epoch; `""` at `seq` 0.
    /// Makes a device's history tamper-evident: a dropped, altered or
    /// reordered batch breaks the chain the cloud recomputes. It is broken when
    /// this matches none of the payloads received for `seq - 1`.
    pub prev_batch_hash: String,
    /// Increments when the chain restarts (a local wipe, a new link, a changed
    /// [`SyncAck::data_epoch`]). The cloud treats `(deviceId, chainEpoch)` as one chain.
    pub chain_epoch: u32,
    /// The build and platform that produced the batch. Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientInfo>,
    /// Capture-health counters since the previous acknowledged batch, so
    /// the cloud can show when a device lost or delayed events. Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_health: Option<CaptureHealth>,
    /// De-duplicated, idle-trimmed billable human-time intervals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intervals: Vec<Interval>,
    /// Per-session rollups (agent wall-clock, harness, repo).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<SessionRollup>,
    /// Token usage — a sibling metric, never a billing base.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub token_usage: Vec<TokenUsage>,
    /// Git artifacts referenced by intervals, for cloud-side anchoring.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactRef>,
    /// Per-day totals for reconciliation (see [`DayRollup`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub day_rollups: Vec<DayRollup>,
    /// Meetings this device detected or the person confirmed (see
    /// [`Meeting`]). Their time rides [`Interval`]s carrying `meetingId`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub meetings: Vec<Meeting>,
    /// Time ranges whose intervals this batch restates IN FULL for its
    /// device. The cloud replaces the device's claims inside each window even
    /// where the batch sends no interval, so re-decomposing a window down to
    /// nothing (a retracted meeting with no work left) removes the stale claim
    /// (D-0085). Empty means "only where my intervals land".
    ///
    /// A window may only come from a builder that read EVERY stored event whose
    /// `at` falls in it (a re-decompose by time, an explicit resync), never
    /// from an ordinary flush: a flush is an event-id slice, and spool replays
    /// insert events with past `at` values, so its time span overlaps minutes
    /// synced in earlier batches. Declaring that span would delete valid claims.
    /// A reader applies each window to ALL of the device's claims, in every
    /// workspace, including ones where this batch lands no interval: a meeting
    /// and the work around it can route to different workspaces. A reader that
    /// applied it per workspace would bill a restated minute twice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<BatchWindow>,
}

/// A range a batch restates in full (see [`AttestationBatch::windows`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BatchWindow {
    /// RFC 3339, inclusive.
    pub started_at: String,
    /// RFC 3339, exclusive.
    pub ended_at: String,
}

/// The build and platform that produced a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    /// The `dirad` version, e.g. `"0.13.0"`.
    pub version: String,
    /// The update channel the device follows (`stable`, `prerelease`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// `macos`, `linux` or `windows`.
    pub os: String,
    /// `aarch64`, `x86_64`, ...
    pub arch: String,
}

/// Capture-health counters, each a count since the previous acknowledged
/// batch (DIRASH-0049). All zero is the healthy case.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CaptureHealth {
    /// Hooks that reached the store late, through the on-disk spool (the hook
    /// shim could not reach the daemon, or the daemon's queue was full).
    #[serde(default)]
    pub spooled: u64,
    /// Of those, hooks the daemon itself spilled because its queue was full.
    #[serde(default)]
    pub spilled: u64,
    /// Hooks lost for good (the spool was unwritable or over its cap).
    #[serde(default)]
    pub dropped: u64,
    /// Sync chunks the cloud rejected repeatedly that the device skipped.
    #[serde(default)]
    pub quarantined: u64,
    /// Hook deliveries the shim recorded as failed, when the device knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_failures: Option<u64>,
}

/// One device's totals for one UTC day and repo, sent so the cloud can
/// reconcile its own daily facts and flag drift. A reconciliation check, not a
/// display source: display buckets come from intervals in the viewer's time
/// zone. Re-sent with a higher `revision` whenever late data changes the day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DayRollup {
    /// UTC calendar day, `YYYY-MM-DD`.
    pub day: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_canonical: Option<String>,
    /// The cloud workspace the repo is pinned to, when the device knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_hint: Option<String>,
    pub human_seconds: u64,
    pub agent_wall_seconds: u64,
    pub sessions: u32,
    pub prompts: u64,
    pub commits: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<DayTokens>,
    /// Estimated USD cost from the bundled pricing table. A label, never billed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cost_usd: Option<f64>,
    /// How many intervals the device holds for this day and repo.
    pub interval_count: u32,
    /// Lowercase hex SHA-256 of the sorted interval ids joined by `\n`.
    pub interval_digest: String,
    /// Starts at 0; incremented each time the day's totals change.
    pub revision: u32,
}

/// Token totals for one model within a [`DayRollup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DayTokens {
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_create: u64,
}

/// Counts describing what happened in a session. Counts only (D-0001):
/// tool categories, not tool names or arguments; numbers of lines and files,
/// never their content or paths. A field the producer did not measure is
/// omitted, never zero-filled.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionStats {
    pub tool_calls: ToolCalls,
    /// Distinct files the agent's tools read or wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_touched: Option<u32>,
    /// Lines the agent's edit/write tools added and removed (counted by the
    /// producer from the tool input, which never leaves the device).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_lines_added: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_lines_removed: Option<u32>,
    /// Subagents the session started: the harness's own start signals where it
    /// has them, else the calls to its subagent tool.
    #[serde(default)]
    pub subagents: u32,
    /// Context compactions. One that the harness announces twice counts once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compactions: Option<u32>,
    /// Times the harness asked the person for permission.
    #[serde(default)]
    pub permission_prompts: u32,
    /// Seconds between a permission request and the next activity in the session.
    #[serde(default)]
    pub approval_wait_seconds: u64,
    /// Test runs the agent started through its shell tool, by outcome. Best
    /// effort: classified from the command's leading words and its exit status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_runs: Option<TestRuns>,
}

/// Tool calls by category. A tool the producer cannot place is `other`;
/// MCP tools count as `mcp` without naming the server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCalls {
    #[serde(default)]
    pub read: u32,
    #[serde(default)]
    pub edit: u32,
    #[serde(default)]
    pub write: u32,
    #[serde(default)]
    pub search: u32,
    #[serde(default)]
    pub shell: u32,
    #[serde(default)]
    pub web: u32,
    #[serde(default)]
    pub mcp: u32,
    #[serde(default)]
    pub task: u32,
    #[serde(default)]
    pub other: u32,
}

/// Test runs by outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TestRuns {
    pub passed: u32,
    pub failed: u32,
}

/// How a piece of work was captured. Drives assurance on the cloud side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// An AI coding harness session (Claude Code, Codex, OpenCode).
    Agent,
    /// A manual `dira start` dira (meeting, manual testing, etc.).
    Manual,
}

/// What a session does relative to other sessions. Absent for an ordinary
/// session; only roles that change how the cloud groups work are named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    /// A coordinating session with no repo of its own: Claude Desktop's
    /// scratch-workspace sessions, or a session that spawned others without
    /// ever working from a repo. Its repo-less time is the "orchestration"
    /// bucket — never guessed onto a repo. A session that spawns others from
    /// its own repo is not one: it keeps its `repoCanonical` and heads a run
    /// only because its children name it as their parent.
    Orchestrator,
}

/// What started a session when it was not a person. Absent for an interactive
/// session, and for one whose origin is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionTrigger {
    /// A Claude Desktop scheduled task fired the session. The producer reads
    /// the transcript's first-turn origin metadata (never its content) to
    /// know.
    Scheduled,
}

/// Which harness produced a session.
///
/// `Generic` is a tool piping events through the JSON-lines adapter — distinct
/// from `Manual` (a human `dira start` dira): these are agent-style events from
/// an unmodeled harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    ClaudeCode,
    Codex,
    Gemini,
    Cursor,
    OpenCode,
    Grok,
    Generic,
    Manual,
}

/// A de-duplicated, idle-trimmed slice of human-engaged time, attributed to a repo.
///
/// `humanSeconds` is the billing base. Project/client grouping is derived in the
/// cloud from the repo — never frozen here.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Interval {
    /// ULID.
    pub id: String,
    /// Canonical repo ref, e.g. `github.com/acme/api`. `None` for unresolved dirs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_canonical: Option<String>,
    /// `git config user.email` of the person the work is attributed to.
    pub identity_email: String,
    pub started_at: String,
    pub ended_at: String,
    /// De-duplicated human-engaged seconds in this interval.
    pub human_seconds: u64,
    /// Optional activity label (e.g. `meeting`, `manual-testing`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// The session this interval was derived from.
    pub source_session: String,
    /// The [`Meeting`] this interval is a slice of; `activity` is then
    /// `meeting`. The device has already decided, on its own timeline, which
    /// seconds were meeting and which were work, so a reader sums intervals as
    /// before and never adds meeting time twice (DIRASH-0063).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meeting_id: Option<String>,
}

/// A meeting, detected from local device-in-use signals or confirmed by the
/// person (DIRASH-0060, DIRASH-0062). Content-free by construction (D-0001):
/// every field is a closed enum, a time, a count bucket, a boolean, a
/// device-minted id, a reference to the workspace's own entities, or a keyed
/// hash. There is nowhere for a title, attendee, address, domain or URL to go.
///
/// Upserted by `(deviceId, id)`; a higher `version` replaces a lower one, never
/// the reverse. A retraction is a record with `state: retracted`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Meeting {
    /// Minted by the daemon at detection; stable across confirm, reassign and retract.
    pub id: String,
    /// Monotonic per meeting.
    pub version: u32,
    pub started_at: String,
    pub ended_at: String,
    pub state: MeetingState,
    /// The evidence family that decided the meeting.
    pub source: MeetingSource,
    pub confidence: MeetingConfidence,
    pub provider_class: ProviderClass,
    /// Which signals were seen, for the cloud's assurance display.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<MeetingEvidence>,
    /// Facts reduced from a matched calendar event, if one matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar: Option<CalendarFacts>,
    /// Where the meeting's time belongs, if the device could tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<MeetingAttribution>,
    /// Seconds of engaged work the device saw during this meeting. Reported for
    /// the "engaged during meetings" view; never added to any total.
    #[serde(default)]
    pub engaged_during_meeting_seconds: u64,
}

/// A meeting's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MeetingState {
    /// Detected with high confidence and recorded.
    Recorded,
    /// Confirmed by the person (a suggestion they accepted, or a recorded meeting they kept).
    Confirmed,
    /// Withdrawn: its intervals are gone and it no longer counts.
    Retracted,
}

/// The evidence family that decided a meeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MeetingSource {
    Device,
    Calendar,
    Presence,
    User,
}

/// How sure the device is. Low-confidence runs stay local suggestions and
/// never cross the wire unconfirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MeetingConfidence {
    High,
    Confirmed,
}

/// The kind of call. Deliberately coarser than the device's app catalogue,
/// so adding an app never changes the wire. Readers map an unknown value to `other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderClass {
    Zoom,
    Teams,
    Slack,
    Webex,
    Meet,
    Discord,
    Facetime,
    Chat,
    Browser,
    InPerson,
    Other,
}

/// A signal family that contributed to a meeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MeetingEvidence {
    Capture,
    Camera,
    Output,
    Window,
    Process,
    Calendar,
    Presence,
}

/// What survives of a matched calendar event after on-device reduction
/// (DIRASH-0064). No title, attendee or domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CalendarFacts {
    pub attendee_bucket: AttendeeBucket,
    pub recurring: bool,
    /// Lowercase hex HMAC-SHA256(workspace salt, calendar UID): groups a recurring
    /// series across a workspace's members, and reveals nothing about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_key: Option<String>,
    /// Any attendee outside the person's own domains (decided on the device).
    pub external: bool,
}

/// Attendee count, bucketed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttendeeBucket {
    One,
    Two,
    ThreeToFive,
    SixToTen,
    ElevenPlus,
}

/// Where a meeting's time belongs, resolved on the device against the
/// workspace's own directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MeetingAttribution {
    /// The workspace's project id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_ref: Option<String>,
    /// The workspace's client id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ref: Option<String>,
    /// Only for `method: context`: the repo with engaged time around the meeting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_canonical: Option<String>,
    pub method: AttributionMethod,
}

/// How a meeting was attributed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttributionMethod {
    User,
    CalendarRule,
    Domain,
    Series,
    /// A suggestion from nearby repo work; never billed unless policy allows.
    Context,
}

/// Per-session rollup. Agent wall-clock sums freely; it is evidence, never billed.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRollup {
    /// Harness session id, or daemon-issued ULID for manual sessions.
    pub session_id: String,
    pub harness: Harness,
    pub kind: SessionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_canonical: Option<String>,
    pub identity_email: String,
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    /// Total agent wall-clock seconds observed for this session.
    pub agent_wall_seconds: u64,
    /// Count of human prompts (user_prompt events) observed in this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<u64>,
    /// The session branch (`git rev-parse --abbrev-ref HEAD`), if resolved. Lets
    /// the cloud anchor commits on this session to the branch it was worked on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Free-text human description for a manual session (`dira log`/`invoice`/`start`
    /// `--note`, or the trailing comment). Purely descriptive — the invoice line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Operational tag for a manual session (`--label`), used locally to select/stop
    /// sessions; surfaced read-only in the cloud.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The cloud runtime the session ran in (`claude-web`, `cursor-cloud`, …),
    /// from `dira_core::runtime::detect`. Absent for local sessions, so the
    /// dashboard can badge cloud-agent work without inferring it from device
    /// labels. Still metadata-only: a runtime name, never content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// The runtime's own session reference (e.g. Claude's remote session id),
    /// letting the dashboard deep-link the harness-side transcript. Only ever
    /// set alongside `runtime`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_session_ref: Option<String>,
    /// The spec slug this session worked under (`openspec:add-csv-import`,
    /// `capture-pipeline`, …) — the slug only, never prose (D-0001). Resolved
    /// producer-side from an explicit `dira start --spec`, an exact `Spec:`
    /// trailer on the session's commits, or an exact branch match; absent when
    /// none applies. Lets the dashboard attribute time, agent share and tokens
    /// per spec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
    /// Set for an orchestrating session (see [`SessionRole`]).
    ///
    /// `role`, `repos` and `workspaceRef` are authoritative on every rollup:
    /// absent means "not set", so a newer rollup that omits one retracts the
    /// value an earlier one sent (a child whose scratch-dir preamble read as an
    /// orchestrator).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<SessionRole>,
    /// Harness session id of the orchestrator that spawned this session, when
    /// the producer could link them. An id only — never a title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    /// Canonical repo refs this session demonstrably touched, sorted and
    /// capped. Set for orchestrators, whose `repoCanonical` stays absent
    /// because no single repo describes them, and for a session
    /// that spawned others from its own repo, which also keeps its
    /// `repoCanonical`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repos: Option<Vec<String>>,
    /// Opaque 16-hex digest of the scratch workspace an orchestrator ran in,
    /// so sibling runs from one workspace can be stacked. Never a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_ref: Option<String>,
    /// What started this session when it was a trigger rather than a person
    /// (see [`SessionTrigger`]). Absent means "not started by a trigger, or
    /// unknown". A trigger is never retracted: a newer rollup that omits it
    /// does not clear one an earlier rollup sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<SessionTrigger>,
    /// The slug of the Claude Desktop scheduled task that started this session
    /// (`dodi-smart-triage-refresh`), only ever set alongside
    /// `trigger = scheduled`. The producer sends it only when it names an
    /// existing directory under `~/.claude/scheduled-tasks/`, so it matches
    /// `[a-z0-9][a-z0-9_-]*` and is at most 64 chars. It is a user-chosen
    /// identifier like a branch name, never prompt text, a task description,
    /// a schedule or SKILL.md content (DIRASH-0046, an exception to D-0001
    /// scoped to this verified identifier).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_name: Option<String>,
    /// What happened in the session, as counts (see [`SessionStats`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<SessionStats>,
    /// The cloud workspace the session's repo is pinned to, when the
    /// device knows it (the repo's committed cloud pin). A routing hint the
    /// cloud validates, never trusts; unrelated to the lineage `workspaceRef`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_hint: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Token usage of one model request. Cost is always an estimate, separate from
/// time.
///
/// **The same request can arrive more than once, with larger counts.** A
/// harness reports usage while an answer streams, so a row that was already
/// acknowledged is sent again, with the same `id`, when its counts grew. The
/// receiver keeps one row per `(deviceId, id)` and stores the **larger** of the
/// old and new value for each of `input`, `output`, `cacheRead`, `cacheCreate`
/// and `cacheCreate1h`. It never adds them, and an older, smaller copy that arrives
/// late changes nothing. `estCostUsd` and `model` come from the copy with the
/// larger `output`.
///
/// Two rows with different `id`s and the same `requestId` are one request too
/// (a transcript copied to a second device). Totals count it once, by the same
/// rule.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    /// Stable for the request on this device. The upsert key.
    pub id: String,
    /// The provider's id for the request, when the harness records one. Opaque;
    /// it says nothing about the content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_canonical: Option<String>,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_create: u64,
    /// How many of the `cacheCreate` tokens were written to be kept for one hour,
    /// which costs more than the usual five minutes. A part of `cacheCreate`:
    /// never added to it, never larger. Absent means 0, and then every write is
    /// priced at the five-minute rate; a harness that does not report the split
    /// looks the same.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_create_1h: u64,
    /// Estimated USD cost from the bundled pricing table. Always a label, never billed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub est_cost_usd: Option<f64>,
    pub at: String,
}

/// What an artifact ref points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Commit,
    PullRequest,
}

/// A git artifact the cloud can anchor against (confirm it exists + author matches).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactRef {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_canonical: Option<String>,
    pub kind: ArtifactKind,
    /// e.g. the PR number or branch ref.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// Commit SHA (the thing the cloud confirms in the remote).
    pub sha: String,
    /// RFC 3339 author date of the commit. Lets the cloud anchor an interval to a
    /// commit by author + time without re-reading the remote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authored_at: Option<String>,
    /// Commit author email — the identity the cloud anchors the commit to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_email: Option<String>,
    /// The session the daemon observed producing this repo at capture time, IFF
    /// unambiguous. Lets the cloud anchor deterministically instead of guessing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session: Option<String>,
    /// `git patch-id --stable` of the commit — a stable hash of the *change* that
    /// survives rebase / amend / cherry-pick (the SHA does not). Lets the cloud
    /// re-anchor work whose original SHA was rewritten out of the remote: it finds
    /// the surviving commit by branch + author + window, then confirms it carries
    /// the same patch-id. Metadata only — never the diff itself.
    ///
    /// Serialized as `changeId` on the wire: it is a stable *change identity*, not
    /// a patch/diff — the privacy invariant denylists the `patch` token to keep
    /// content off the wire, and this id (a SHA-1 over the normalized diff) is not
    /// content.
    #[serde(default, rename = "changeId", skip_serializing_if = "Option::is_none")]
    pub patch_id: Option<String>,
    /// **Squash-resilient session signal.** `git patch-id --stable` over the
    /// session's *cumulative* diff (`merge-base(upstream, HEAD)..HEAD`), not this
    /// one commit. A squash-merge collapses N commits into one whose combined diff
    /// matches none of the per-commit `changeId`s — but it equals this cumulative
    /// id when the base hasn't moved, so the cloud can re-anchor the squashed
    /// commit by an exact match. Carried per artifact (the commits of a session
    /// share it) so an artifact-only flush still ships it.
    ///
    /// Named `sessionChangeId` (not `*PatchId`/`*Diff*`): a stable change identity,
    /// never the diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_change_id: Option<String>,
    /// **Squash-resilient session signal.** Repo-relative paths the session changed
    /// across the cumulative range. Survives squash *and* rebase (the squashed
    /// commit touches the union of paths), enabling fuzzy path-set overlap when
    /// `sessionChangeId` misses (base moved / conflict resolution). Paths only —
    /// no file content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touched_paths: Option<Vec<String>>,
    /// **Squash-resilient session signal.** Per touched path, the git post-image
    /// blob SHA at the session tip — the object id git already stores. A squashed
    /// commit's tree carries the same blob SHA for any file not further modified
    /// during the squash, so blob-set overlap is a robust content-*identity* anchor
    /// the cloud can verify against the remote (which exposes the same blob SHAs).
    ///
    /// `blobs` is git's own term (no denylisted token); each entry is a path + an
    /// object id, never file content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blobs: Option<Vec<BlobRef>>,
    /// Lines the commit added and removed (`git diff --numstat`), counts
    /// only. With the session's `agentLinesAdded` the cloud can estimate how
    /// much of a commit the agent wrote, and must label it an estimate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines_added: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines_removed: Option<u32>,
}

/// One touched path and its git post-image blob SHA — a content-identity pointer
/// (the object id git stores), never the file's bytes. Part of the squash-resilient
/// anchoring signals on [`ArtifactRef`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobRef {
    /// Repo-relative path the session changed.
    pub path: String,
    /// The git blob object id (SHA) for that path at the session tip.
    pub blob: String,
}

/// A signed live-presence heartbeat as it travels over the wire.
///
/// Mirrors [`Envelope`] exactly (same framing, same signing rule): the signature
/// is computed over the canonical-JSON (RFC 8785) encoding of `payload` only.
/// Presence is a separate, additive channel from the attestation `Envelope` — it
/// carries no billing facts, only which sessions are currently live.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PresenceEnvelope {
    /// Semver of this contract.
    pub schema_version: String,
    /// The [`ServerMeta::generation`] this is meant for.
    pub generation: String,
    /// The device that produced and signed this heartbeat.
    pub device_id: String,
    /// The presence heartbeat being attested to.
    pub payload: PresencePing,
    /// Over `JCS(payload)`, context `dira/v1/presence` (see [`signing`]).
    pub sig: String,
}

/// A single heartbeat: the set of sessions a device considers live right now.
///
/// Heartbeats are stateless snapshots — the cloud derives liveness from the most
/// recent ping per device, never by accumulating deltas.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PresencePing {
    /// The producing device (matches the envelope).
    pub device_id: String,
    /// RFC 3339 timestamp the heartbeat was assembled.
    pub sent_at: String,
    /// The sessions this device currently considers live.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<PresenceSession>,
    /// The device's configured presence TTL in seconds — how long the cloud should
    /// treat this beat as fresh before considering the device offline. Sent in-band
    /// so the cloud knows the device's intended TTL even before it answers with a
    /// [`PresenceAck`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_ttl_secs: Option<u64>,
}

/// A live session as seen at heartbeat time. Presence-only — never a billing base.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PresenceSession {
    /// Harness session id, or daemon-issued ULID for manual sessions.
    pub session_id: String,
    pub harness: Harness,
    pub kind: SessionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_canonical: Option<String>,
    /// The session branch (`git rev-parse --abbrev-ref HEAD`), if resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `git config user.email` of the person the session is attributed to.
    pub identity_email: String,
    /// RFC 3339 timestamp the session started.
    pub started_at: String,
    /// RFC 3339 timestamp of the last activity signal observed for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_signal_at: Option<String>,
    /// Human-engaged seconds observed for this session so far. Evidence, not billed.
    pub engaged_seconds: u64,
    /// Active agent run-time in seconds (gap-counted, idle gaps excluded) — NOT
    /// session wall span.
    pub agent_wall_seconds: u64,
    /// Whether the session is currently idle (no recent activity signal).
    pub idle: bool,
}

/// The body of every 4xx a device route answers with.
///
/// `error` is a stable machine code. A device acts on the ones in
/// [`error_codes`] and treats any other as "about this request". A 4xx without
/// this body did not come from this contract's cloud.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorResponse {
    pub error: String,
    /// One sentence for a person. Never echoes the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The [`ErrorResponse::error`] codes a device knows.
pub mod error_codes {
    /// 401. The device is not linked, or was removed. Link again.
    pub const UNKNOWN_DEVICE: &str = "unknown_device";
    /// 403. The runner token this device was linked with was revoked.
    ///
    /// The device stops until it is linked again.
    pub const RUNNER_REVOKED: &str = "runner_revoked";
    /// 401. The signature does not verify under the registered key.
    pub const BAD_SIGNATURE: &str = "bad_signature";
    /// 409. The envelope names another generation. Nothing was stored.
    pub const WRONG_GENERATION: &str = "wrong_generation";
    /// 400. This cloud does not read the envelope's major version.
    pub const UNSUPPORTED_SCHEMA_VERSION: &str = "unsupported_schema_version";
    /// 400. `sentAt` is too far from the cloud's clock.
    pub const STALE_REQUEST: &str = "stale_request";
    /// 409. Signed by a key this device has already replaced.
    ///
    /// The rotation that installed the current key, sent again, is not stale. It
    /// gets the same answer.
    pub const STALE_ROTATION: &str = "stale_rotation";
    /// 400. No such link code or runner token, or it expired or was revoked.
    ///
    /// One answer for all of these, so a stranger learns nothing. Never a 404.
    pub const INVALID_CODE: &str = "invalid_code";
    /// 409. The code, or this nonce of a runner token, was spent already.
    ///
    /// By a different request: the same one again gets the same answer.
    pub const CODE_USED: &str = "code_used";
    /// 409. The key already belongs to a device.
    pub const KEY_IN_USE: &str = "key_in_use";
    /// 400. The body is not JSON.
    pub const INVALID_JSON: &str = "invalid_json";
    /// 400. The body does not match the contract.
    pub const INVALID_REQUEST: &str = "invalid_request";
    /// 400. The public key is not one.
    pub const INVALID_KEY: &str = "invalid_key";
    /// 413. The body is over the size limit.
    pub const TOO_LARGE: &str = "too_large";
    /// 429, with `Retry-After`.
    pub const RATE_LIMITED: &str = "rate_limited";
    /// 403 on knowledge. The workspace did not opt in.
    pub const KNOWLEDGE_DISABLED: &str = "knowledge_disabled";
    /// 400 on knowledge. The workspace takes metadata only.
    pub const CONTENT_NOT_ALLOWED: &str = "content_not_allowed";
}

/// The answer to an accepted batch, on ingest and knowledge.
///
/// A 2xx is an acknowledgement only when it carries this body with the
/// `batchId` that was sent. Anything else (a proxy page, another service, an
/// empty body) acknowledges nothing: the device keeps the batch and its cursors
/// and tries again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SyncAck {
    /// The batch this answers.
    pub batch_id: String,
    /// How many records of this batch the cloud has **not** stored durably. `0`
    /// means everything is safe.
    ///
    /// Above `0` the device sends the batch again, with backoff, 5 times in all.
    /// Then it moves on, so a record the cloud cannot store never blocks later
    /// batches. It keeps the batch as stored with gaps, shows it to the person,
    /// and sends it again on a full `dira device resync`. So the cloud must
    /// process a `batchId` it knows again when something of it was missing.
    /// Every record is an upsert, which makes that safe.
    ///
    /// Required, so that a cloud that does not know cannot look complete. A
    /// duplicate of a record the cloud holds is not missing, and neither is one a
    /// workspace rule told it not to keep.
    pub records_missing: u64,
    /// Records this batch newly added. Omitted when the cloud does not count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<u64>,
    /// Records the cloud already had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicates: Option<u64>,
    /// The largest `batchId` the cloud holds for this device. The time in it is
    /// that of the newest event the batch covers. For display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_batch_id: Option<String>,
    /// Changes when the same cloud lost records it had acknowledged (a restore
    /// from a backup). The device then sends everything again, under a new
    /// `chainEpoch`. A cloud that starts empty changes its
    /// [`ServerMeta::generation`] instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_epoch: Option<String>,
}

/// The cloud's typed response to a successful `POST /api/device/v1/presence`.
///
/// Returned on a 2xx. `ttl_secs` is the TTL the cloud will actually honor for
/// this device (it may clamp the device's requested `presence_ttl_secs`), and
/// `next_beat_hint_secs` is an optional adaptive-cadence hint the daemon can use
/// to pace future beats.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PresenceAck {
    /// RFC 3339 timestamp the cloud processed the beat. Empty when unknown.
    #[serde(default)]
    pub server_time: String,
    /// The TTL the cloud honors for this device, in seconds.
    #[serde(default)]
    pub ttl_secs: u64,
    /// Optional hint: how many seconds the daemon should wait before the next
    /// beat. `None` = the daemon keeps its configured cadence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_beat_hint_secs: Option<u64>,
}

/// Which cloud this is and what it accepts, from `GET /api/device/v1/meta`.
/// Unsigned and public.
///
/// A device reads it before it sends anything, and again at least every ten
/// minutes while it sends. Without a readable answer it sends nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServerMeta {
    /// Names this cloud's data. An opaque value made once, when the database is
    /// created, and kept through every deploy, migration and restore. A new or
    /// emptied database gets a new one.
    ///
    /// A device remembers the generation it was linked to and sends only to
    /// that one. On any other it stops every sender, says so, and loses
    /// nothing; linking again accepts the new generation and sends everything
    /// from the start.
    pub generation: String,
    /// The newest contract version the cloud supports.
    pub schema_version: String,
    /// The oldest contract version the cloud still accepts.
    pub min_schema_version: String,
    /// Request-body encodings ingest accepts besides identity, e.g.
    /// `["zstd"]`. Absent means none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept_encodings: Vec<String>,
}

/// A request to replace a device's signing key, sent to
/// `POST /api/device/v1/rotate-key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RotateKeyRequest {
    /// The device whose key is rotating.
    pub device_id: String,
    /// The key the cloud will register.
    pub new_public_key: signing::DevicePublicKey,
    /// RFC 3339 timestamp the rotation was requested. A retry repeats it. For the
    /// record only: what makes a rotation stale is the key that signed it.
    pub rotated_at: String,
}

/// A signed key-rotation request.
///
/// Two signatures over the same payload: the current key authorizes the swap,
/// and the new key proves the device holds it. The cloud checks both, then
/// replaces the key in one step. The batch chain continues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RotateKeyEnvelope {
    /// Semver of this contract.
    pub schema_version: String,
    /// The [`ServerMeta::generation`] this is meant for.
    pub generation: String,
    /// The device (matches `payload.deviceId`).
    pub device_id: String,
    /// The rotation request being attested to.
    pub payload: RotateKeyRequest,
    /// By the **current** key, context `dira/v1/rotate-key`.
    pub sig: String,
    /// By the **new** key, context `dira/v1/rotate-key-new`.
    pub new_key_sig: String,
}

/// The answer to a rotation the cloud committed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RotateKeyAck {
    /// Lowercase hex SHA-256 of the raw bytes of the key now registered.
    pub fingerprint: String,
}

/// A request for the device owner's billing summary, sent to
/// `POST /api/device/v1/billing/summary`.
///
/// The request is a *query*, not a fact: it names the device asking, when it
/// asked (freshness window, like presence), and the period it wants. It stays
/// policy-free — no money, rate, or currency field. The cloud's *response*
/// carries those, and is deliberately **not** part of this contract (billing is
/// resolved late, in the cloud; the daemon parses the response tolerantly, see
/// the module invariants).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BillingSummaryRequest {
    /// The device asking (matches the envelope).
    pub device_id: String,
    /// RFC 3339 timestamp the request was assembled. The cloud rejects requests
    /// outside its freshness window (`stale_request`), bounding replays.
    pub sent_at: String,
    /// The summary period, e.g. `"week"` (rolling 7 days ending now). A string,
    /// not an enum, so new periods are additive without a schema major bump.
    pub period: String,
}

/// A signed billing-summary request as it travels over the wire.
///
/// Mirrors [`Envelope`] exactly (same framing, same signing rule): the signature
/// is computed over the canonical-JSON (RFC 8785) encoding of `payload` only.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BillingSummaryEnvelope {
    /// Semver of this contract.
    pub schema_version: String,
    /// The [`ServerMeta::generation`] this is meant for.
    pub generation: String,
    /// The device that produced and signed this request.
    pub device_id: String,
    /// The billing-summary request being attested to.
    pub payload: BillingSummaryRequest,
    /// Over `JCS(payload)`, context `dira/v1/billing-summary` (see [`signing`]).
    pub sig: String,
}

/// A signed knowledge batch as it travels to `POST /api/device/v1/knowledge`.
///
/// Mirrors [`Envelope`] exactly (same framing, same signing rule): the signature
/// is computed over the canonical-JSON (RFC 8785) encoding of `payload` only.
/// Knowledge is a **separate, consent-gated channel** beside attestations — it
/// never rides [`AttestationBatch`] (decision D-0001), has its own sync cursors,
/// and flows only when the producer's `[sync] knowledge` knob is enabled AND the
/// workspace has opted in cloud-side.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeEnvelope {
    /// Semver of this contract.
    pub schema_version: String,
    /// The [`ServerMeta::generation`] this is meant for.
    pub generation: String,
    /// The device that produced and signed this batch.
    pub device_id: String,
    /// The knowledge batch being attested to.
    pub payload: KnowledgeBatch,
    /// Over `JCS(payload)`, context `dira/v1/knowledge` (see [`signing`]).
    pub sig: String,
}

/// The unit of knowledge sync: zavet decisions, specs, trailer refs, guard
/// events, and per-repo coverage stats captured locally.
///
/// Idempotent by `batchId` (deterministic over the covered items + tier, so a
/// crash-retry re-sends identical bytes) and by per-item natural keys cloud-side
/// — wipe-and-resync reproduces cloud state.
///
/// **Tiering.** At `tier: "metadata"` (the default when the channel is enabled
/// at all) every content field — `bodyMd` on decisions and specs, `value` on
/// trailer refs — is `None`/absent: ids, slugs, titles, status, globs, shas,
/// trailer keys + decision refs, and counts are enough for dashboards to show
/// structure, cost, and guard telemetry without any prose. `tier: "full"`
/// populates them, and only a workspace that separately opted in stores them.
/// [`KnowledgeBatch::strip_content`] is the producer-side downgrade.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeBatch {
    /// Deterministic idempotency key for this batch (content-derived, not a ULID).
    pub batch_id: String,
    /// The producing device (matches the envelope).
    pub device_id: String,
    /// RFC 3339 timestamp the batch was assembled.
    pub generated_at: String,
    /// `"metadata"` or `"full"` — what the batch was built under. A string, not
    /// an enum, so new tiers are additive without a schema major bump. The cloud
    /// gates on the actual content fields too, never on this label alone.
    pub tier: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<KnowledgeDecision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub specs: Vec<KnowledgeSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trailer_refs: Vec<KnowledgeTrailerRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guard_events: Vec<KnowledgeGuardEvent>,
    /// Per-repo coverage/capture snapshot (see [`KnowledgeRepoStats`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_stats: Vec<KnowledgeRepoStats>,
    /// `dira loop lint` results for repos that hold a loop recipe (see
    /// [`KnowledgeLoopLint`]). Metadata at every tier (D-0001, DIRASH-0070), so
    /// [`KnowledgeBatch::strip_content`] leaves it alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loop_lints: Vec<KnowledgeLoopLint>,
}

impl KnowledgeBatch {
    /// Downgrade this batch to the metadata tier in place: every consent-gated
    /// content field is cleared and the tier label follows. This is what the
    /// daemon applies when the cloud answers `content_not_allowed` — sync never
    /// wedges, content never leaves without both consents. `batchId` is NOT
    /// touched: it is content-derived (and tier-sensitive), so the producer
    /// must recompute it after stripping before re-sending.
    pub fn strip_content(&mut self) {
        for d in &mut self.decisions {
            d.body_md = None;
            for c in &mut d.checks {
                c.command = None;
            }
        }
        for s in &mut self.specs {
            s.body_md = None;
            for c in &mut s.checks {
                c.command = None;
            }
            if let Some(src) = &mut s.source {
                src.requirement_bodies.clear();
                src.task_bodies.clear();
                src.summary_md = None;
                src.tracker_refs.clear();
            }
        }
        for t in &mut self.trailer_refs {
            t.value = None;
        }
        self.tier = "metadata".to_string();
    }
}

/// One zavet decision record, metadata-first.
///
/// `recordSha` is the git blob oid of the record file (a content-identity
/// pointer like [`BlobRef::blob`], never the file's bytes). `bodyMd` is the
/// consent-gated content field — `None` at the metadata tier.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeDecision {
    /// Canonical repo ref, e.g. `github.com/acme/api`.
    pub repo_canonical: String,
    /// Canonical decision id, e.g. `D-0042`.
    pub id: String,
    /// Filename-derived slug, e.g. `attestation-wire-is-content-free`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// `active` | `superseded` (open set — stored verbatim).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Repo-relative path of the record file.
    pub path: String,
    /// Human title — metadata (it names the record, like a filename).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Git blob oid of the record file (identity pointer, not content).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_sha: Option<String>,
    /// Commit that first introduced the record (first-sight provenance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_commit: Option<String>,
    /// Most recent commit that touched the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<String>,
    /// Author date of the introducing commit, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Author date of the latest touching commit, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// The session attributed to the introducing commit, if uniquely known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session: Option<String>,
    /// How the record came to be: `recorded` | `reverse-engineered` | …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// True only after a human confirmed the record matches reality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    /// Guard globs (active enforcement surface).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guards: Vec<String>,
    /// Every lineage pointer the record declares, in its order. The only
    /// lineage on the wire. A `corrected-by` or `amends` link does not change
    /// `status`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<KnowledgeLink>,
    /// How this record's invariants are verified — see [`KnowledgeCheck`] for
    /// why only half of a check crosses at the metadata tier.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<KnowledgeCheck>,
    /// CONTENT (consent-gated): the record body markdown. `None` unless the
    /// batch is full-tier. Allowlisted in the no-content-fields invariant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_md: Option<String>,
}

/// A pointer from one decision to another. Ids and an enum word: metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeLink {
    /// `supersedes` | `superseded-by` | `corrected-by` | `amends` (open set —
    /// ignore a kind you do not know).
    pub kind: String,
    /// Canonical decision id. May name a record that was never captured.
    pub to: String,
}

/// One verification binding on a decision or spec.
///
/// The split is deliberate, and follows D-0001's rule that content needs its
/// own opt-in. A `label` names an invariant the way a `title` names a record —
/// metadata. A `command` is a line of the repo's own build configuration: it
/// can name internal tooling, hosts and paths nobody agreed to publish by
/// turning knowledge sync on. So the label rides at every tier and the command
/// is consent-gated exactly like `bodyMd`.
///
/// An unlabeled check has `label == command` at the source, so the metadata
/// tier degrades to a label that reads like a command. That is not a leak: it
/// is the name its author chose, in the same position `title` already
/// occupies.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeCheck {
    /// Human label for the invariant. Metadata.
    pub label: String,
    /// CONTENT (consent-gated): the command that verifies it. `None` unless
    /// the batch is full-tier. Allowlisted in the no-content-fields invariant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// One living spec, metadata-first. Same tiering rules as [`KnowledgeDecision`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeSpec {
    /// Canonical repo ref.
    pub repo_canonical: String,
    /// Filename-stem identity, e.g. `capture-pipeline`.
    pub slug: String,
    /// Spec document version (bumped on regeneration).
    pub version: u64,
    /// `designed` | `session` | `reverse-engineered`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// `low` | `med` | `high`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
    /// The spec's self-reported date (frontmatter `date:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// True only after a human confirmed spec-matches-code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    /// Repo-relative path of the spec file.
    pub path: String,
    /// Human title — metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Git blob oid of the spec file (identity pointer, not content).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session: Option<String>,
    /// Git pathspecs the spec covers (staleness surface).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Linked decision ids (frontmatter ∪ body refs, canonical, deduplicated).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<String>,
    /// Feature-level scenarios proving this spec's behavior still holds. Same
    /// label/command tiering as a decision's — see [`KnowledgeCheck`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<KnowledgeCheck>,
    /// CONTENT (consent-gated): the spec body markdown. `None` unless the
    /// batch is full-tier. Allowlisted in the no-content-fields invariant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_md: Option<String>,
    /// Set only for source-backed units (OpenSpec, Spec Kit, BMAD,
    /// superpowers) — see [`SpecSource`]. `path` then holds the unit's primary
    /// document and `first_commit`/`last_commit`/`created_at`/`updated_at`
    /// carry the unit's git history. Absent for native zavet specs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SpecSource>,
}

/// Spec-framework provenance and shape for a source-backed [`KnowledgeSpec`]
/// (slug `<kind>:<id>`, `origin: external`, never `verified`).
///
/// Everything outside the "full tier" block is metadata: identifiers, enums,
/// counts, timestamps and blob oids — requirement and task *ids* are
/// identifiers the framework itself prints, not prose. The full-tier block is
/// consent-gated exactly like `bodyMd`: cleared by
/// [`KnowledgeBatch::strip_content`] and pinned in the no-content-fields
/// invariant. Assignees and any personal frontmatter fields never cross.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpecSource {
    /// `openspec` | `speckit` | `bmad` | `superpowers` (open set).
    pub kind: String,
    /// The unit id within its framework, e.g. `add-csv-import`.
    pub id: String,
    /// Declared source root, repo-relative (`openspec`, `specs`, …).
    pub root: String,
    /// The framework's own version, when it can be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework_version: Option<String>,
    /// Normalised lifecycle: `proposed` | `active` | `in-progress` | `review` |
    /// `done` | `archived` | `removed` | `unresolved`.
    pub state: String,
    /// The framework's own state word, verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_state: Option<String>,
    /// RFC 3339 instant dira observed `state` change (stamped producer-side).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_changed_at: Option<String>,
    /// The date the unit closed (`2026-09-30`), when the framework records one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_on: Option<String>,
    /// Initiative / epic / capability / feature grouping, when the kind has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<SpecGroup>,
    /// OpenSpec capability directory names touched by the unit's deltas.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// `low` | `medium` | `high` (BMAD epic frontmatter only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<String>,
    /// The unit's files with their git blob oids (identity pointers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unit_files: Vec<UnitFile>,
    /// Paths the framework *claims* the unit will touch — a claim, never
    /// coverage (coverage stays in `KnowledgeSpec.paths`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_paths: Vec<String>,
    /// Requirement / scenario / task shape counts.
    #[serde(default)]
    pub counts: SpecCounts,
    /// Requirement ids with state — ids only, never the requirement text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirement_refs: Vec<RequirementRef>,
    /// Task ids with progress — ids only, never the task text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_refs: Vec<TaskRef>,
    /// Planned-vs-touched drift counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<SpecDrift>,
    /// CONTENT (consent-gated): requirement text by id. Empty unless the
    /// batch is full-tier. Named `*_bodies`, never `*_body`, so the whole-token
    /// denylist stays meaningful; allowlisted by exact path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirement_bodies: Vec<BodyRef>,
    /// CONTENT (consent-gated): task text by id. Empty unless full-tier.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_bodies: Vec<BodyRef>,
    /// CONTENT (consent-gated): the unit summary (proposal "Why", Spec Kit
    /// summary, epic description). `None` unless full-tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_md: Option<String>,
    /// CONTENT (consent-gated): tracker references (`GH#123`, `PROJ-42`) from
    /// framework frontmatter. Empty unless full-tier — they can name private
    /// trackers, so they ride with the content tier.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracker_refs: Vec<String>,
}

/// A spec unit's grouping (BMAD initiative / epic, Spec Kit feature number,
/// OpenSpec capability).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpecGroup {
    /// `initiative` | `epic` | `capability` | `feature` (open set).
    pub kind: String,
    /// The group's identifier.
    pub id: String,
}

/// One file of a spec unit, identified by git blob oid (never its bytes).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UnitFile {
    /// Repo-relative path.
    pub path: String,
    /// Git blob oid.
    pub oid: String,
}

/// Shape counts of a spec unit. All metadata; zero when the kind has no such
/// concept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpecCounts {
    #[serde(default)]
    pub req_total: u32,
    #[serde(default)]
    pub req_added: u32,
    #[serde(default)]
    pub req_modified: u32,
    #[serde(default)]
    pub req_removed: u32,
    #[serde(default)]
    pub req_renamed: u32,
    #[serde(default)]
    pub req_open: u32,
    #[serde(default)]
    pub scenarios: u32,
    #[serde(default)]
    pub tasks_total: u32,
    #[serde(default)]
    pub tasks_done: u32,
    #[serde(default)]
    pub tasks_parallel: u32,
    #[serde(default)]
    pub stories: u32,
    /// Story counts by status word (BMAD), e.g. `{"done": 3, "ready": 2}`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub story_status: BTreeMap<String, u32>,
}

/// A requirement's id and state. The id (`R1`, `FR-001`) is an identifier; the
/// requirement text is full-tier only ([`SpecSource::requirement_bodies`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequirementRef {
    pub id: String,
    /// `added` | `modified` | `removed` | `renamed` | `open` | `declared`.
    pub state: String,
    #[serde(default)]
    pub scenarios: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
}

/// A task's id and progress. The task text is full-tier only
/// ([`SpecSource::task_bodies`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskRef {
    pub id: String,
    #[serde(default)]
    pub done: bool,
    /// The user story the task belongs to (`US1`), when the kind has them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub story: Option<String>,
    #[serde(default)]
    pub parallel: bool,
    /// `backlog` | `ready` | `in-progress` | `review` | `done` (BMAD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Planned-vs-touched drift counts for a spec unit. No "satisfied" or
/// "compliant" judgement is ever carried.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpecDrift {
    pub planned_untouched: u32,
    pub touched_unplanned: u32,
    pub edited_with_implementation: bool,
}

/// A requirement or task id with its markdown text — CONTENT (consent-gated),
/// only ever inside the allowlisted [`SpecSource`] full-tier fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BodyRef {
    pub id: String,
    pub md: String,
}

/// One commit trailer occurrence: the key and the decision it references.
///
/// The trailer's free-text `value` is CONTENT (author prose, like a commit
/// message) — `None` at the metadata tier; keys + refs alone already draw the
/// decision↔commit graph.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeTrailerRef {
    /// Canonical repo ref, when resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_canonical: Option<String>,
    /// Commit sha carrying the trailer.
    pub sha: String,
    /// Position of this trailer within the commit's trailer block.
    pub seq: u32,
    /// Trailer key, lowercased: `why` | `refs` | `supersedes` | `spec` | …
    pub key: String,
    /// First canonical `D-NNNN` referenced by the value, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    /// CONTENT (consent-gated): the trailer's free text. `None` unless the
    /// batch is full-tier (policy-gated: the token denylist cannot see the
    /// word `value`, so the metadata-tier test pins its absence explicitly).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// For a `spec` trailer: the comma-split values that EXACTLY match a
    /// captured spec slug. Those slugs already cross as `KnowledgeSpec.slug`,
    /// so this is metadata at every tier and survives
    /// [`KnowledgeBatch::strip_content`] — it is what lets a metadata-tier
    /// workspace join commits to specs (per-spec effort and throughput).
    /// Never free text: a value that is not a known slug is simply absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spec_refs: Vec<String>,
}

/// One guard event (shown / blocked / complied / overridden / superseded) —
/// pure telemetry, always metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeGuardEvent {
    /// ULID (the idempotency key for this event).
    pub id: String,
    /// RFC 3339 receive time.
    pub at: String,
    /// Canonical repo ref, when resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_canonical: Option<String>,
    /// The decision the event concerns.
    pub decision_id: String,
    /// Event kind — stored verbatim (a plugin newer than the daemon degrades
    /// to "recorded, filtered at query time").
    pub kind: String,
    /// Repo-relative path involved, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    /// The attributed session, if uniquely known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Per-repo knowledge coverage/capture snapshot, computed producer-side (only
/// the daemon can walk git history and match paths against guard/spec globs).
/// Counts only — feeds the dashboard's "Knowledge coverage" and "Capture
/// ratio" tiles. Upserted per repo cloud-side (a snapshot, not a stream).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeRepoStats {
    /// Canonical repo ref.
    pub repo_canonical: String,
    /// The **effective** rolling window the counts cover, in days.
    ///
    /// Capped at 90, but clamped down to the days since the repo adopted
    /// `.zavet/`: counting commits from before the practice existed as "missed
    /// capture" made the ratios read far too low on repos with long history
    /// (issue #67). Consumers should render this value rather than assume 90.
    pub window_days: u32,
    /// Distinct paths touched by commits inside the window.
    pub active_paths: u64,
    /// Of those, paths covered by an active guard glob or any captured spec
    /// (every spec contributes its globs, verified or not — D-0017).
    pub covered_paths: u64,
    /// Non-merge commits in the window touching non-`.zavet/` paths.
    pub nontrivial_commits: u64,
    /// Of those, commits carrying at least one knowledge trailer.
    pub trailer_commits: u64,
    /// RFC 3339 timestamp the snapshot was computed.
    pub computed_at: String,
    /// RFC 3339 author date of the commit that added `.zavet/` — when the repo
    /// adopted the practice these counts measure. `None` when it can't be dated.
    ///
    /// Lets a consumer say *why* `window_days` is short ("coverage over the 34
    /// days since zavet started") instead of a bare number that reads like a bug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zavet_since: Option<String>,
    /// Spec frameworks declared via `spec-source:` in `.zavet/config`, with
    /// unit counts by normalised state. Metadata (kinds, roots, counts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spec_sources: Vec<RepoSpecSource>,
    /// Of `nontrivial_commits`, those citing any captured spec slug in a
    /// `Spec:` trailer. Sits next to `trailer_commits`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_cited_commits: Option<u32>,
}

/// One repo's loop recipe lint, as `dira loop lint` computed it on the device
/// (DIRASH-0070). The cloud's loop assay scores it (proba D-0098).
///
/// Ids, enums and a content identity only: no finding summary, no remedy, no
/// override reason, no recipe text. The recipe is named by its repo-relative
/// path and its git blob oid, which the cloud can compare with the blob it
/// reads through the GitHub App without either side shipping the file.
/// Upserted per (repo, recipe blob) cloud-side: a snapshot, not a stream.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeLoopLint {
    /// Canonical repo ref, e.g. `github.com/acme/api`.
    pub repo_canonical: String,
    /// Repo-relative path of the recipe, `.dira/loop.yml` by default.
    pub recipe_path: String,
    /// Git blob oid of the recipe file as linted (`git hash-object`: SHA-1 of
    /// `"blob <len>\0"` + bytes, lowercase hex). The recipe's content identity.
    pub recipe_blob_oid: String,
    /// The `CATALOGUE_VERSION` of `contract/check-catalogue.json` the lint ran
    /// against, so the cloud reads each id with the right definition.
    pub catalogue_version: u32,
    /// One result per loop check (`L1`..`L15`), in catalogue order. Empty when
    /// the recipe does not parse, names an unsupported version, or has a broken
    /// reference: the lint stops before the review checks then.
    #[serde(default)]
    pub results: Vec<LoopLintResult>,
}

/// One loop check's outcome. Severity overrides are already applied: a check
/// the recipe turned `off` reads `pass`, as `dira loop lint` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoopLintResult {
    /// A loop check id from the catalogue, `L1`..`L15`.
    pub id: String,
    pub status: LoopLintStatus,
    /// For `warn` and `fail` only: the severity after the recipe's overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<LoopLintSeverity>,
    /// The decision id the recipe's override cites, when an override changed
    /// this check's severity (an `off` override that turns it into `pass`
    /// included). An id only; the override's reason stays local.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overridden_by: Option<String>,
}

/// A finding's severity after overrides. `off` never appears: an `off`
/// finding reads `pass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LoopLintSeverity {
    Required,
    Advisory,
}

/// A loop check's status, `dira loop lint`'s level renamed for the wire
/// (`ok` is `pass`). A check whose inputs are missing skips, never fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LoopLintStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

/// One declared spec-framework source in a repo, with its unit census.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RepoSpecSource {
    /// `openspec` | `speckit` | `bmad` | `superpowers`.
    pub kind: String,
    /// Declared root, repo-relative.
    pub root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework_version: Option<String>,
    /// Number of units found under the root.
    #[serde(default)]
    pub units: u32,
    /// Unit counts by normalised state.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_state: BTreeMap<String, u32>,
}

/// Emit-only root gathering every RESPONSE shape the cloud produces.
///
/// schemars walks from a root type, and every other root here is a *request*
/// envelope — so a response type, which nothing requests, is reachable from no
/// root and never gets a schema emitted. The cloud then hand-authors its
/// counterpart with nothing to compare it against: exactly the gap that let the
/// `grok` harness variant sit missing from the cloud's enum through several
/// releases of green CI.
///
/// One root rather than a file each because they share a lifecycle.
///
/// Never constructed, on either side. It exists so `emit-schema` has something
/// to walk; the emitted `$defs` are what the cloud generates its types from.
/// Content-free like every other type here (D-0001) — these are acks and error
/// codes, and nothing prose-bearing may be added to any of them.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContractResponses {
    /// Every device route, on a 4xx.
    pub error: ErrorResponse,
    /// Ingest and knowledge, on a 2xx.
    pub sync_ack: SyncAck,
    pub presence_ack: PresenceAck,
    pub server_meta: ServerMeta,
    pub rotate_key_ack: RotateKeyAck,
    /// Claim and login finish, on a 2xx.
    pub device_binding: device::DeviceBinding,
    pub login_start: device::LoginStartResponse,
    pub login_poll: device::LoginPollResponse,
    pub analytics_ack: analytics::AnalyticsAck,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_roundtrips_through_json() {
        let env = Envelope {
            schema_version: SCHEMA_VERSION.to_string(),
            generation: "g".into(),
            device_id: "01J0DEVICE".to_string(),
            payload: AttestationBatch {
                batch_id: "01J0BATCH".to_string(),
                device_id: "01J0DEVICE".to_string(),
                generated_at: "2026-06-27T10:00:00Z".to_string(),
                intervals: vec![],
                sessions: vec![],
                token_usage: vec![],
                artifacts: vec![],
                seq: 0,
                prev_batch_hash: String::new(),
                chain_epoch: 0,
                client: None,
                capture_health: None,
                day_rollups: Vec::new(),
                meetings: Vec::new(),
                windows: Vec::new(),
            },
            sig: "deadbeef".to_string(),
        };
        let json = serde_json::to_string(&env).unwrap();
        // camelCase on the wire.
        assert!(json.contains("\"schemaVersion\""));
        assert!(json.contains("\"deviceId\""));
        let back: Envelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back.schema_version, SCHEMA_VERSION);
    }

    #[test]
    fn empty_collections_are_omitted_from_the_wire() {
        let batch = AttestationBatch {
            batch_id: "b".into(),
            device_id: "d".into(),
            generated_at: "t".into(),
            intervals: vec![],
            sessions: vec![],
            token_usage: vec![],
            artifacts: vec![],
            seq: 0,
            prev_batch_hash: String::new(),
            chain_epoch: 0,
            client: None,
            capture_health: None,
            day_rollups: Vec::new(),
            meetings: Vec::new(),
            windows: Vec::new(),
        };
        let json = serde_json::to_string(&batch).unwrap();
        assert!(!json.contains("intervals"));
    }

    #[test]
    fn presence_ttl_is_omitted_when_none() {
        // A ping without an explicit TTL must not serialize `presenceTtlSecs`.
        let ping = PresencePing {
            device_id: "d".into(),
            sent_at: "t".into(),
            sessions: vec![],
            presence_ttl_secs: None,
        };
        let json = serde_json::to_string(&ping).unwrap();
        assert!(!json.contains("presenceTtlSecs"));
        assert!(!json.contains("sessions"));
    }

    #[test]
    fn presence_ttl_serializes_in_camel_case_when_set() {
        let ping = PresencePing {
            device_id: "d".into(),
            sent_at: "t".into(),
            sessions: vec![],
            presence_ttl_secs: Some(75),
        };
        let json = serde_json::to_string(&ping).unwrap();
        assert!(json.contains("\"presenceTtlSecs\":75"));
        let back: PresencePing = serde_json::from_str(&json).unwrap();
        assert_eq!(back.presence_ttl_secs, Some(75));
    }

    #[test]
    fn presence_ack_roundtrips_with_hint() {
        let ack = PresenceAck {
            server_time: "2026-06-29T10:00:00Z".into(),
            ttl_secs: 75,
            next_beat_hint_secs: Some(20),
        };
        let json = serde_json::to_string(&ack).unwrap();
        assert!(json.contains("\"ttlSecs\":75"));
        assert!(json.contains("\"nextBeatHintSecs\":20"));
        let back: PresenceAck = serde_json::from_str(&json).unwrap();
        assert_eq!(back.ttl_secs, 75);
        assert_eq!(back.next_beat_hint_secs, Some(20));
    }

    #[test]
    fn an_ack_must_say_how_much_is_missing() {
        let ack: SyncAck =
            serde_json::from_str(r#"{"batchId":"01ABC","recordsMissing":0}"#).unwrap();
        assert_eq!((ack.batch_id.as_str(), ack.records_missing), ("01ABC", 0));
        assert_eq!(ack.accepted, None, "unreported is unknown, not zero");
        for bad in ["{}", r#"{"batchId":"01ABC"}"#, r#"{"recordsMissing":0}"#] {
            assert!(serde_json::from_str::<SyncAck>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn meta_must_name_its_generation() {
        let meta: ServerMeta = serde_json::from_str(
            r#"{"generation":"g1","schemaVersion":"1.0.0","minSchemaVersion":"1.0.0"}"#,
        )
        .unwrap();
        assert_eq!(meta.generation, "g1");
        assert!(meta.accept_encodings.is_empty());
        // What a 0.x cloud answers.
        assert!(serde_json::from_str::<ServerMeta>(
            r#"{"schemaVersion":"2.3.0","minSchemaVersion":"1.2.0","capabilities":[]}"#
        )
        .is_err());
    }

    #[test]
    fn links_are_the_only_lineage_on_the_wire() {
        let json = serde_json::to_string(&full_knowledge_batch()).unwrap();
        assert!(json.contains("\"links\":[{\"kind\":\"corrected-by\""));
        for gone in ["\"supersedes\"", "\"correctedBy\""] {
            assert!(!json.contains(gone), "{gone}");
        }
    }

    #[test]
    fn a_rotation_carries_both_signatures() {
        let env = RotateKeyEnvelope {
            schema_version: SCHEMA_VERSION.into(),
            generation: "g".into(),
            device_id: "d".into(),
            payload: RotateKeyRequest {
                device_id: "d".into(),
                new_public_key: signing::DevicePublicKey {
                    alg: Default::default(),
                    key: "k".into(),
                },
                rotated_at: "2026-06-29T10:00:00Z".into(),
            },
            sig: "s".into(),
            new_key_sig: "n".into(),
        };
        let mut json = serde_json::to_value(&env).unwrap();
        assert_eq!(json["payload"]["newPublicKey"]["alg"], signing::ALGORITHM);
        json.as_object_mut().unwrap().remove("newKeySig");
        assert!(serde_json::from_value::<RotateKeyEnvelope>(json).is_err());
    }

    // The emit root is only useful if it stays complete: a fifth response type
    // added without a field here would be reachable from no root, get no
    // schema, and leave the cloud hand-authoring it again — the exact gap
    // `ContractResponses` was introduced to close, reopened silently.
    #[test]
    fn responses_schema_covers_every_response_type() {
        let schema = serde_json::to_string(&schemars::schema_for!(ContractResponses)).unwrap();
        for name in [
            "ErrorResponse",
            "SyncAck",
            "PresenceAck",
            "ServerMeta",
            "RotateKeyAck",
            "DeviceBinding",
            "LoginStartResponse",
            "LoginPollResponse",
        ] {
            assert!(
                schema.contains(&format!("\"{name}\"")),
                "{name} is missing from responses.schema.json — add it to ContractResponses"
            );
        }
    }

    // Content-bearing terms that must never name a wire field. Matched against
    // whole snake_case *tokens* of a field name (not raw substrings), so a
    // legitimate metadata field like `source_session` (token `source` is NOT
    // on the list) is unaffected while a content field like `prompt_text`,
    // `diff`, or `source_code` is caught. Keeping it token-level avoids both
    // false positives (substring of an innocent word) and the `source_session`
    // collision a bare "source" substring rule would cause.
    const DENY: &[&str] = &[
        "prompt", "content", "diff", "body", "text", "patch", "code", "snippet",
    ];

    /// The ONLY sanctioned content-bearing wire fields, as exact normalized
    /// JSON paths (arrays flattened to `[]`). These are the knowledge
    /// channel's consent-gated fields: populated exclusively at `tier: "full"`
    /// under the producer's explicit `[sync] knowledge = "full"` knob, and
    /// stored only by a workspace that separately opted in (see D-0001 and
    /// docs/zavet.md). Anything content-shaped outside this list still fails
    /// the invariant.
    const CONTENT_ALLOWLIST: &[&str] = &[
        "payload.decisions[].bodyMd",
        "payload.specs[].bodyMd",
        "payload.decisions[].checks[].command",
        "payload.specs[].checks[].command",
        // Spec-source full tier. The container paths hold no denied
        // token themselves; they are listed so the metadata-tier test proves
        // `strip_content` empties every one of them.
        "payload.specs[].source.requirementBodies",
        "payload.specs[].source.requirementBodies[].md",
        "payload.specs[].source.taskBodies",
        "payload.specs[].source.taskBodies[].md",
        "payload.specs[].source.summaryMd",
        "payload.specs[].source.trackerRefs",
    ];

    /// Login codes: one-time secrets the cloud minted, not captured content.
    /// They trip the `code` token and are named here by exact path.
    const CREDENTIAL_PATHS: &[&str] = &["loginPoll.deviceCode", "loginFinish.payload.deviceCode"];

    fn public_key() -> signing::DevicePublicKey {
        signing::DevicePublicKey {
            alg: Default::default(),
            key: "pk".into(),
        }
    }

    /// Every request that gives a device its identity, every field set.
    fn full_device_auth() -> device::DeviceAuthRequests {
        let client = Some(ClientInfo {
            version: "1.0.0".into(),
            channel: Some("stable".into()),
            os: "macos".into(),
            arch: "aarch64".into(),
        });
        device::DeviceAuthRequests {
            claim: device::ClaimEnvelope {
                schema_version: SCHEMA_VERSION.into(),
                payload: device::ClaimRequest {
                    credential: device::ClaimCredential::LinkCode { value: "c".into() },
                    public_key: public_key(),
                    client_nonce: "n".into(),
                    sent_at: "t".into(),
                    label: Some("laptop".into()),
                    client: client.clone(),
                },
                sig: "sig".into(),
            },
            login_start: device::LoginStartRequest {
                schema_version: SCHEMA_VERSION.into(),
                public_key: public_key(),
                label: Some("laptop".into()),
                client,
            },
            login_poll: device::LoginPollRequest {
                schema_version: SCHEMA_VERSION.into(),
                device_code: "dc".into(),
            },
            login_finish: device::LoginFinishEnvelope {
                schema_version: SCHEMA_VERSION.into(),
                payload: device::LoginFinishRequest {
                    device_code: "dc".into(),
                    challenge: "ch".into(),
                    public_key: public_key(),
                },
                sig: "sig".into(),
            },
        }
    }

    // Split a field name (snake_case on disk, camelCase on the wire) into its
    // lowercase word tokens.
    fn tokens(name: &str) -> Vec<String> {
        // Insert a separator at camelCase humps, then split on `_`.
        let mut s = String::new();
        for (i, ch) in name.chars().enumerate() {
            if ch.is_ascii_uppercase() && i > 0 {
                s.push('_');
            }
            s.push(ch.to_ascii_lowercase());
        }
        s.split('_')
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect()
    }

    // Collect every (normalized path, key) pair of a serialized wire value:
    // objects extend the path with `.key`, arrays with `[]`. Serializing a
    // fully-populated instance (not Default) guarantees `Option` and `Vec`
    // fields are present so they're inspected too.
    fn collect_paths(v: &serde_json::Value, prefix: &str, out: &mut Vec<(String, String)>) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, val) in map {
                    let path = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };
                    out.push((path.clone(), k.clone()));
                    collect_paths(val, &path, out);
                }
            }
            serde_json::Value::Array(arr) => {
                let path = format!("{prefix}[]");
                for val in arr {
                    collect_paths(val, &path, out);
                }
            }
            _ => {}
        }
    }

    /// A fully-populated full-tier spec source (every field set).
    fn full_spec_source() -> SpecSource {
        SpecSource {
            kind: "openspec".into(),
            id: "add-csv-import".into(),
            root: "openspec".into(),
            framework_version: Some("0.9.1".into()),
            state: "active".into(),
            native_state: Some("in-progress".into()),
            state_changed_at: Some("2026-09-30T10:00:00Z".into()),
            closed_on: Some("2026-09-30".into()),
            group: Some(SpecGroup {
                kind: "capability".into(),
                id: "csv-import".into(),
            }),
            capabilities: vec!["csv-import".into()],
            risk: Some("low".into()),
            unit_files: vec![UnitFile {
                path: "openspec/changes/add-csv-import/proposal.md".into(),
                oid: "blob3".into(),
            }],
            planned_paths: vec!["src/import/csv.ts".into()],
            counts: SpecCounts {
                req_total: 3,
                req_added: 2,
                req_modified: 1,
                scenarios: 4,
                tasks_total: 5,
                tasks_done: 2,
                tasks_parallel: 1,
                stories: 2,
                story_status: BTreeMap::from([("done".into(), 1)]),
                ..Default::default()
            },
            requirement_refs: vec![RequirementRef {
                id: "R1".into(),
                state: "added".into(),
                scenarios: 2,
                capability: Some("csv-import".into()),
            }],
            task_refs: vec![TaskRef {
                id: "1.2".into(),
                done: true,
                story: Some("US1".into()),
                parallel: false,
                status: Some("done".into()),
            }],
            drift: Some(SpecDrift {
                planned_untouched: 1,
                touched_unplanned: 3,
                edited_with_implementation: false,
            }),
            requirement_bodies: vec![BodyRef {
                id: "R1".into(),
                md: "full-tier requirement prose".into(),
            }],
            task_bodies: vec![BodyRef {
                id: "1.2".into(),
                md: "full-tier task prose".into(),
            }],
            summary_md: Some("full-tier summary prose".into()),
            tracker_refs: vec!["GH#123".into()],
        }
    }

    /// A fully-populated full-tier knowledge batch — every field `Some`/non-empty
    /// so the denylist walk and the strip test inspect all of them.
    fn full_knowledge_batch() -> KnowledgeBatch {
        KnowledgeBatch {
            batch_id: "kb".into(),
            device_id: "d".into(),
            generated_at: "t".into(),
            tier: "full".into(),
            decisions: vec![KnowledgeDecision {
                repo_canonical: "github.com/acme/api".into(),
                id: "D-0001".into(),
                slug: Some("wire-is-metadata-only".into()),
                status: Some("active".into()),
                path: ".zavet/decisions/D-0001-wire.md".into(),
                title: Some("Wire is metadata only".into()),
                record_sha: Some("blob1".into()),
                first_commit: Some("c1".into()),
                last_commit: Some("c2".into()),
                created_at: Some("t1".into()),
                updated_at: Some("t2".into()),
                source_session: Some("s1".into()),
                origin: Some("recorded".into()),
                verified: Some(true),
                guards: vec!["contract/**".into()],
                links: vec![KnowledgeLink {
                    kind: "corrected-by".into(),
                    to: "D-0002".into(),
                }],
                checks: vec![KnowledgeCheck {
                    label: "wire carries no content fields".into(),
                    command: Some("full-tier command".into()),
                }],
                body_md: Some("## Decision\nfull-tier prose".into()),
            }],
            specs: vec![KnowledgeSpec {
                repo_canonical: "github.com/acme/api".into(),
                slug: "capture-pipeline".into(),
                version: 2,
                origin: Some("session".into()),
                confidence: Some("high".into()),
                date: Some("2026-07-16".into()),
                verified: Some(false),
                path: ".zavet/specs/capture-pipeline.md".into(),
                title: Some("Capture pipeline".into()),
                record_sha: Some("blob2".into()),
                first_commit: Some("c1".into()),
                last_commit: Some("c2".into()),
                created_at: Some("t1".into()),
                updated_at: Some("t2".into()),
                source_session: Some("s1".into()),
                paths: vec!["cli/dirad/src/capture.rs".into()],
                decisions: vec!["D-0001".into()],
                checks: vec![KnowledgeCheck {
                    label: "capture survives a rewritten branch".into(),
                    command: Some("full-tier command".into()),
                }],
                body_md: Some("## Overview\nfull-tier prose".into()),
                source: Some(full_spec_source()),
            }],
            trailer_refs: vec![KnowledgeTrailerRef {
                repo_canonical: Some("github.com/acme/api".into()),
                sha: "sha1".into(),
                seq: 0,
                key: "refs".into(),
                decision_id: Some("D-0001".into()),
                value: Some("D-0001 full-tier prose".into()),
                spec_refs: vec!["openspec:add-csv-import".into()],
            }],
            guard_events: vec![KnowledgeGuardEvent {
                id: "01J0EVENT".into(),
                at: "t".into(),
                repo_canonical: Some("github.com/acme/api".into()),
                decision_id: "D-0001".into(),
                kind: "guard_blocked".into(),
                file_path: Some("contract/src/lib.rs".into()),
                session_id: Some("s1".into()),
            }],
            repo_stats: vec![KnowledgeRepoStats {
                repo_canonical: "github.com/acme/api".into(),
                window_days: 90,
                active_paths: 120,
                covered_paths: 80,
                nontrivial_commits: 40,
                trailer_commits: 25,
                computed_at: "t".into(),
                zavet_since: Some("2026-06-01T00:00:00Z".into()),
                spec_sources: vec![RepoSpecSource {
                    kind: "openspec".into(),
                    root: "openspec".into(),
                    framework_version: Some("0.9.1".into()),
                    units: 3,
                    by_state: BTreeMap::from([("active".into(), 2), ("archived".into(), 1)]),
                }],
                spec_cited_commits: Some(12),
            }],
            // Populated so the content-token walk covers loop lints.
            loop_lints: vec![KnowledgeLoopLint {
                repo_canonical: "github.com/acme/api".into(),
                recipe_path: ".dira/loop.yml".into(),
                recipe_blob_oid: "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".into(),
                catalogue_version: 2,
                results: vec![LoopLintResult {
                    id: "L1".into(),
                    status: LoopLintStatus::Warn,
                    severity: Some(LoopLintSeverity::Advisory),
                    overridden_by: Some("DODI-00065".into()),
                }],
            }],
        }
    }

    /// Privacy invariant (Phase 4e): the wire contract must never carry payload
    /// content — no prompt text, file contents, diffs, message bodies, or raw
    /// source. The absence of these is the privacy guarantee (see the module-level
    /// "Metadata only" invariant). This test fails if any contract struct ever
    /// grows such a field, catching a regression at the schema boundary.
    ///
    /// The knowledge channel's consent-gated content fields are the single
    /// audited exception, subtracted as **exact paths** via `CONTENT_ALLOWLIST`
    /// (never token names) — a new `bodyMd` anywhere else still fails, and the
    /// full-tier `KnowledgeEnvelope` sits in the instance list so the allowlist
    /// is exercised, not assumed. The metadata-tier guarantee has its own test:
    /// `knowledge_metadata_tier_is_content_free`.
    ///
    /// Scope is the *wire contract only*. We deliberately do NOT scan the local
    /// store, whose `artifacts.message` column holds commit messages — that lives
    /// on-disk and never crosses the device → cloud boundary (the `ArtifactRef`
    /// wire type omits it). The denylist is matched case-insensitively against the
    /// snake_case field name, so camelCase wire names (`messageText`) are covered.
    #[test]
    fn wire_contract_carries_no_content_fields() {
        let envelope = Envelope {
            schema_version: SCHEMA_VERSION.into(),
            generation: "g".into(),
            device_id: "d".into(),
            payload: AttestationBatch {
                batch_id: "b".into(),
                device_id: "d".into(),
                generated_at: "t".into(),
                intervals: vec![Interval {
                    id: "i".into(),
                    repo_canonical: Some("r".into()),
                    identity_email: "e".into(),
                    started_at: "s".into(),
                    ended_at: "e".into(),
                    human_seconds: 1,
                    activity: Some("a".into()),
                    source_session: "ss".into(),
                    // Populated so the content-token walk covers meetings.
                    meeting_id: Some("m".into()),
                }],
                sessions: vec![SessionRollup {
                    session_id: "s".into(),
                    harness: Harness::ClaudeCode,
                    kind: SessionKind::Agent,
                    repo_canonical: Some("r".into()),
                    identity_email: "e".into(),
                    started_at: "s".into(),
                    ended_at: Some("e".into()),
                    agent_wall_seconds: 1,
                    prompts: Some(1),
                    branch: Some("b".into()),
                    note: None,
                    label: None,
                    // Populated so the content-token walk covers the runtime.
                    runtime: Some("claude-web".into()),
                    runtime_session_ref: Some("cse".into()),
                    // Populated so the content-token walk covers the spec.
                    spec: Some("openspec:add-csv-import".into()),
                    // Populated so the content-token walk covers the lineage.
                    role: Some(SessionRole::Orchestrator),
                    parent_session: Some("ps".into()),
                    repos: Some(vec!["r".into()]),
                    workspace_ref: Some("0123456789abcdef".into()),
                    // Populated so the content-token walk covers the trigger.
                    trigger: Some(SessionTrigger::Scheduled),
                    trigger_name: Some("dodi-smart-triage-refresh".into()),
                    stats: Some(SessionStats {
                        tool_calls: ToolCalls {
                            read: 1,
                            edit: 1,
                            ..ToolCalls::default()
                        },
                        files_touched: Some(1),
                        agent_lines_added: Some(1),
                        agent_lines_removed: Some(1),
                        subagents: 1,
                        compactions: Some(1),
                        permission_prompts: 1,
                        approval_wait_seconds: 1,
                        test_runs: Some(TestRuns {
                            passed: 1,
                            failed: 0,
                        }),
                    }),
                    workspace_hint: Some("w".into()),
                }],
                token_usage: vec![TokenUsage {
                    id: "t".into(),
                    request_id: Some("req_1".into()),
                    session_id: "s".into(),
                    repo_canonical: Some("r".into()),
                    model: "m".into(),
                    input: 1,
                    output: 1,
                    cache_read: 1,
                    cache_create: 1,
                    cache_create_1h: 1,
                    est_cost_usd: Some(1.0),
                    at: "t".into(),
                }],
                artifacts: vec![ArtifactRef {
                    id: "a".into(),
                    repo_canonical: Some("r".into()),
                    kind: ArtifactKind::Commit,
                    git_ref: Some("g".into()),
                    sha: "sha".into(),
                    authored_at: Some("t".into()),
                    author_email: Some("e".into()),
                    source_session: Some("ss".into()),
                    patch_id: Some("pid".into()),
                    session_change_id: Some("scid".into()),
                    touched_paths: Some(vec!["src/lib.rs".into()]),
                    blobs: Some(vec![BlobRef {
                        path: "src/lib.rs".into(),
                        blob: "deadbeef".into(),
                    }]),
                    lines_added: Some(1),
                    lines_removed: Some(1),
                }],
                seq: 0,
                prev_batch_hash: String::new(),
                chain_epoch: 0,
                client: Some(ClientInfo {
                    version: "1.0.0".into(),
                    channel: Some("stable".into()),
                    os: "macos".into(),
                    arch: "aarch64".into(),
                }),
                capture_health: Some(CaptureHealth {
                    spooled: 1,
                    spilled: 1,
                    dropped: 1,
                    quarantined: 1,
                    hook_failures: Some(1),
                }),
                // Populated so the content-token walk covers the counters.
                day_rollups: vec![DayRollup {
                    day: "2026-11-09".into(),
                    repo_canonical: Some("r".into()),
                    workspace_hint: Some("w".into()),
                    human_seconds: 1,
                    agent_wall_seconds: 1,
                    sessions: 1,
                    prompts: 1,
                    commits: 1,
                    tokens: vec![DayTokens {
                        model: "m".into(),
                        input: 1,
                        output: 1,
                        cache_read: 1,
                        cache_create: 1,
                    }],
                    est_cost_usd: Some(1.0),
                    interval_count: 1,
                    interval_digest: "d".into(),
                    revision: 0,
                }],
                // Populated so the content-token walk covers meetings.
                meetings: vec![Meeting {
                    id: "m".into(),
                    version: 1,
                    started_at: "s".into(),
                    ended_at: "e".into(),
                    state: MeetingState::Confirmed,
                    source: MeetingSource::Device,
                    confidence: MeetingConfidence::High,
                    provider_class: ProviderClass::Zoom,
                    evidence: vec![MeetingEvidence::Capture],
                    calendar: Some(CalendarFacts {
                        attendee_bucket: AttendeeBucket::ThreeToFive,
                        recurring: true,
                        series_key: Some("k".into()),
                        external: true,
                    }),
                    attribution: Some(MeetingAttribution {
                        project_ref: Some("p".into()),
                        client_ref: Some("c".into()),
                        repo_canonical: Some("r".into()),
                        method: AttributionMethod::Domain,
                    }),
                    engaged_during_meeting_seconds: 1,
                }],
                windows: vec![BatchWindow {
                    started_at: "s".into(),
                    ended_at: "e".into(),
                }],
            },
            sig: "sig".into(),
        };
        let presence = PresenceEnvelope {
            schema_version: SCHEMA_VERSION.into(),
            generation: "g".into(),
            device_id: "d".into(),
            payload: PresencePing {
                device_id: "d".into(),
                sent_at: "t".into(),
                sessions: vec![PresenceSession {
                    session_id: "s".into(),
                    harness: Harness::ClaudeCode,
                    kind: SessionKind::Agent,
                    repo_canonical: Some("r".into()),
                    branch: Some("b".into()),
                    identity_email: "e".into(),
                    started_at: "s".into(),
                    last_signal_at: Some("t".into()),
                    engaged_seconds: 1,
                    agent_wall_seconds: 1,
                    idle: false,
                }],
                presence_ttl_secs: Some(60),
            },
            sig: "sig".into(),
        };
        let rotate = RotateKeyEnvelope {
            schema_version: SCHEMA_VERSION.into(),
            generation: "g".into(),
            device_id: "d".into(),
            payload: RotateKeyRequest {
                device_id: "d".into(),
                new_public_key: public_key(),
                rotated_at: "t".into(),
            },
            sig: "sig".into(),
            new_key_sig: "sig".into(),
        };
        let billing = BillingSummaryEnvelope {
            schema_version: SCHEMA_VERSION.into(),
            generation: "g".into(),
            device_id: "d".into(),
            payload: BillingSummaryRequest {
                device_id: "d".into(),
                sent_at: "t".into(),
                period: "week".into(),
            },
            sig: "sig".into(),
        };

        let knowledge = KnowledgeEnvelope {
            schema_version: SCHEMA_VERSION.into(),
            generation: "g".into(),
            device_id: "d".into(),
            payload: full_knowledge_batch(),
            sig: "sig".into(),
        };

        let auth = full_device_auth();
        let mut fields = Vec::new();
        collect_paths(&serde_json::to_value(&auth).unwrap(), "", &mut fields);
        assert_eq!(
            fields
                .iter()
                .filter(|(p, _)| CREDENTIAL_PATHS.contains(&p.as_str()))
                .count(),
            CREDENTIAL_PATHS.len()
        );
        fields.retain(|(p, _)| !CREDENTIAL_PATHS.contains(&p.as_str()));
        collect_paths(&serde_json::to_value(&envelope).unwrap(), "", &mut fields);
        collect_paths(&serde_json::to_value(&presence).unwrap(), "", &mut fields);
        collect_paths(&serde_json::to_value(&rotate).unwrap(), "", &mut fields);
        collect_paths(&serde_json::to_value(&billing).unwrap(), "", &mut fields);
        // The allowlist must actually be exercised, not vacuously true.
        let before = fields.len();
        collect_paths(&serde_json::to_value(&knowledge).unwrap(), "", &mut fields);
        assert!(
            fields.len() > before,
            "knowledge envelope produced no fields"
        );
        let allowlisted_seen = fields
            .iter()
            .filter(|(p, _)| CONTENT_ALLOWLIST.contains(&p.as_str()))
            .count();
        assert_eq!(
            allowlisted_seen,
            CONTENT_ALLOWLIST.len(),
            "every CONTENT_ALLOWLIST path must appear in the full-tier instance \
             (a stale allowlist entry is a hole in the invariant)"
        );

        for (path, key) in &fields {
            if CONTENT_ALLOWLIST.contains(&path.as_str()) {
                continue;
            }
            for tok in tokens(key) {
                assert!(
                    !DENY.contains(&tok.as_str()),
                    "wire field `{path}` contains denylisted content token `{tok}` — \
                     the contract must not carry payload content (prompt/diff/body/etc.) \
                     outside the consent-gated CONTENT_ALLOWLIST"
                );
            }
        }
    }

    /// The metadata tier is content-free BY CONSTRUCTION: after
    /// [`KnowledgeBatch::strip_content`] a fully-populated batch serializes
    /// with zero denied tokens, zero allowlisted paths, and no trailer `value`
    /// key. The trailer `value` matters especially — the word carries no
    /// denied token, so the path/token walk above cannot see it; this test is
    /// its real guard (titles, by decision, are metadata and stay).
    #[test]
    fn knowledge_metadata_tier_is_content_free() {
        let mut batch = full_knowledge_batch();
        batch.strip_content();
        assert_eq!(batch.tier, "metadata");

        let mut fields = Vec::new();
        collect_paths(&serde_json::to_value(&batch).unwrap(), "", &mut fields);
        for (path, key) in &fields {
            assert!(
                !CONTENT_ALLOWLIST.contains(&path.as_str()),
                "metadata tier must not serialize allowlisted content path `{path}`"
            );
            assert!(
                key != "value",
                "metadata tier must not serialize trailer `value` (path `{path}`)"
            );
            for tok in tokens(key) {
                assert!(
                    !DENY.contains(&tok.as_str()),
                    "metadata-tier field `{path}` carries denied token `{tok}`"
                );
            }
        }
        // Titles are metadata by design decision — they must survive the strip.
        let json = serde_json::to_string(&batch).unwrap();
        assert!(json.contains("\"title\""));
        assert!(!json.contains("\"bodyMd\""));
    }

    #[test]
    fn strip_content_clears_every_spec_source_full_tier_field() {
        let mut batch = full_knowledge_batch();
        batch.strip_content();
        let src = batch.specs[0].source.as_ref().expect("source survives");
        assert!(src.requirement_bodies.is_empty());
        assert!(src.task_bodies.is_empty());
        assert!(src.summary_md.is_none());
        assert!(src.tracker_refs.is_empty());
        // Metadata survives the strip.
        assert_eq!(src.kind, "openspec");
        assert_eq!(src.requirement_refs[0].id, "R1");
        assert_eq!(src.task_refs[0].id, "1.2");
        assert_eq!(src.unit_files[0].oid, "blob3");
        assert_eq!(src.counts.tasks_done, 2);
        assert_eq!(
            batch.trailer_refs[0].spec_refs,
            vec!["openspec:add-csv-import"]
        );
        assert_eq!(batch.repo_stats[0].spec_sources[0].units, 3);
        assert_eq!(batch.repo_stats[0].spec_cited_commits, Some(12));
        let json = serde_json::to_string(&batch).unwrap();
        for gone in [
            "requirementBodies",
            "taskBodies",
            "summaryMd",
            "trackerRefs",
            "full-tier requirement prose",
            "full-tier task prose",
            "full-tier summary prose",
        ] {
            assert!(!json.contains(gone), "metadata tier leaked `{gone}`");
        }
    }

    #[test]
    fn spec_source_roundtrips_camel_case_and_payloads_without_it_parse() {
        let batch = full_knowledge_batch();
        let json = serde_json::to_string(&batch).unwrap();
        for key in [
            "\"source\":{",
            "\"frameworkVersion\"",
            "\"nativeState\"",
            "\"stateChangedAt\"",
            "\"closedOn\"",
            "\"unitFiles\"",
            "\"plannedPaths\"",
            "\"reqTotal\":3",
            "\"storyStatus\"",
            "\"requirementRefs\"",
            "\"taskRefs\"",
            "\"plannedUntouched\":1",
            "\"editedWithImplementation\":false",
            "\"specRefs\":[\"openspec:add-csv-import\"]",
            "\"specSources\"",
            "\"byState\"",
            "\"specCitedCommits\":12",
        ] {
            assert!(json.contains(key), "missing wire key {key}");
        }
        let back: KnowledgeBatch = serde_json::from_str(&json).unwrap();
        let src = back.specs[0].source.as_ref().unwrap();
        assert_eq!(src.requirement_bodies[0].md, "full-tier requirement prose");
        assert_eq!(src.counts.story_status.get("done"), Some(&1));
        assert_eq!(back.repo_stats[0].spec_sources[0].by_state["active"], 2);

        // A batch without the optional keys deserializes.
        let mut old = serde_json::to_value(&batch).unwrap();
        old["specs"][0].as_object_mut().unwrap().remove("source");
        old["trailerRefs"][0]
            .as_object_mut()
            .unwrap()
            .remove("specRefs");
        let rs = old["repoStats"][0].as_object_mut().unwrap();
        rs.remove("specSources");
        rs.remove("specCitedCommits");
        let old: KnowledgeBatch = serde_json::from_value(old).unwrap();
        assert!(old.specs[0].source.is_none());
        assert!(old.trailer_refs[0].spec_refs.is_empty());
        assert!(old.repo_stats[0].spec_sources.is_empty());
        assert_eq!(old.repo_stats[0].spec_cited_commits, None);

        // And absent, none of the keys reach the wire.
        let mut bare = batch;
        bare.specs[0].source = None;
        bare.trailer_refs[0].spec_refs.clear();
        bare.repo_stats[0].spec_sources.clear();
        bare.repo_stats[0].spec_cited_commits = None;
        let json = serde_json::to_string(&bare).unwrap();
        for absent in ["\"source\"", "specRefs", "specSources", "specCitedCommits"] {
            assert!(!json.contains(absent), "`{absent}` should be omitted");
        }
    }

    #[test]
    fn session_spec_roundtrips_and_is_omitted_when_none() {
        let mut s = SessionRollup {
            session_id: "s".into(),
            harness: Harness::ClaudeCode,
            kind: SessionKind::Agent,
            repo_canonical: None,
            identity_email: "e".into(),
            started_at: "t".into(),
            ended_at: None,
            agent_wall_seconds: 1,
            prompts: None,
            branch: None,
            note: None,
            label: None,
            runtime: None,
            runtime_session_ref: None,
            spec: Some("bmad:epic-1".into()),
            role: None,
            parent_session: None,
            repos: None,
            workspace_ref: None,
            trigger: None,
            trigger_name: None,
            stats: None,
            workspace_hint: None,
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"spec\":\"bmad:epic-1\""));
        let back: SessionRollup = serde_json::from_str(&json).unwrap();
        assert_eq!(back.spec.as_deref(), Some("bmad:epic-1"));
        s.spec = None;
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("spec"));
        let old: SessionRollup = serde_json::from_str(&json).unwrap();
        assert_eq!(old.spec, None);
    }

    #[test]
    fn session_orchestration_fields_roundtrip_and_are_omitted_when_none() {
        let mut s = SessionRollup {
            session_id: "s".into(),
            harness: Harness::ClaudeCode,
            kind: SessionKind::Agent,
            repo_canonical: None,
            identity_email: "e".into(),
            started_at: "t".into(),
            ended_at: None,
            agent_wall_seconds: 1,
            prompts: None,
            branch: None,
            note: None,
            label: None,
            runtime: None,
            runtime_session_ref: None,
            spec: None,
            role: Some(SessionRole::Orchestrator),
            parent_session: Some("parent".into()),
            repos: Some(vec!["github.com/a/b".into(), "github.com/a/c".into()]),
            workspace_ref: Some("0123456789abcdef".into()),
            trigger: Some(SessionTrigger::Scheduled),
            trigger_name: Some("dodi-smart-triage-refresh".into()),
            stats: None,
            workspace_hint: None,
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"trigger\":\"scheduled\""));
        assert!(json.contains("\"triggerName\":\"dodi-smart-triage-refresh\""));
        assert!(json.contains("\"role\":\"orchestrator\""));
        assert!(json.contains("\"parentSession\":\"parent\""));
        assert!(json.contains("\"repos\":[\"github.com/a/b\",\"github.com/a/c\"]"));
        assert!(json.contains("\"workspaceRef\":\"0123456789abcdef\""));
        let back: SessionRollup = serde_json::from_str(&json).unwrap();
        assert_eq!(back.role, Some(SessionRole::Orchestrator));
        assert_eq!(back.repos.as_ref().map(Vec::len), Some(2));
        assert_eq!(back.trigger, Some(SessionTrigger::Scheduled));
        assert_eq!(
            back.trigger_name.as_deref(),
            Some("dodi-smart-triage-refresh")
        );

        s.role = None;
        s.parent_session = None;
        s.repos = None;
        s.workspace_ref = None;
        s.trigger = None;
        s.trigger_name = None;
        let json = serde_json::to_string(&s).unwrap();
        for absent in [
            "role",
            "parentSession",
            "repos",
            "workspaceRef",
            "trigger",
            "triggerName",
        ] {
            assert!(!json.contains(absent), "`{absent}` should be omitted");
        }
        let old: SessionRollup = serde_json::from_str(&json).unwrap();
        assert_eq!(old.role, None);
    }

    #[test]
    fn knowledge_envelope_roundtrips_camel_case() {
        let env = KnowledgeEnvelope {
            schema_version: SCHEMA_VERSION.into(),
            generation: "g".into(),
            device_id: "d".into(),
            payload: full_knowledge_batch(),
            sig: "sig".into(),
        };
        let json = serde_json::to_string(&env).unwrap();
        // The local content_hash rides the wire under the evasive-but-honest
        // name `recordSha` (token `content` is denied; precedent: patch_id →
        // changeId).
        assert!(json.contains("\"recordSha\""));
        assert!(!json.contains("content_hash"));
        assert!(json.contains("\"trailerRefs\""));
        assert!(json.contains("\"repoStats\""));
        assert!(json.contains("\"windowDays\":90"));
        let back: KnowledgeEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back.payload.decisions[0].id, "D-0001");
        assert_eq!(back.payload.specs[0].version, 2);
        assert_eq!(back.payload.tier, "full");
    }

    #[test]
    fn knowledge_empty_collections_are_omitted() {
        let batch = KnowledgeBatch {
            batch_id: "kb".into(),
            device_id: "d".into(),
            generated_at: "t".into(),
            tier: "metadata".into(),
            decisions: vec![],
            specs: vec![],
            trailer_refs: vec![],
            guard_events: vec![],
            repo_stats: vec![],
            loop_lints: vec![],
        };
        let json = serde_json::to_string(&batch).unwrap();
        assert!(!json.contains("loopLints"));
        assert!(!json.contains("decisions"));
        assert!(!json.contains("guardEvents"));
        assert!(!json.contains("repoStats"));
    }

    #[test]
    fn artifact_ref_session_signals_roundtrip_camel_case() {
        // The squash-resilient signals serialize under their camelCase wire names
        // and round-trip; `blobs` entries carry `path` + `blob` only.
        let r = ArtifactRef {
            id: "sha".into(),
            repo_canonical: Some("github.com/acme/api".into()),
            kind: ArtifactKind::Commit,
            git_ref: Some("feat/x".into()),
            sha: "sha".into(),
            authored_at: None,
            author_email: None,
            source_session: None,
            patch_id: None,
            session_change_id: Some("3e53248".into()),
            touched_paths: Some(vec!["a.rs".into(), "b.rs".into()]),
            blobs: Some(vec![BlobRef {
                path: "a.rs".into(),
                blob: "de98044".into(),
            }]),
            lines_added: None,
            lines_removed: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"sessionChangeId\":\"3e53248\""));
        assert!(json.contains("\"touchedPaths\":[\"a.rs\",\"b.rs\"]"));
        assert!(json.contains("\"blobs\":[{\"path\":\"a.rs\",\"blob\":\"de98044\"}]"));
        let back: ArtifactRef = serde_json::from_str(&json).unwrap();
        assert_eq!(back.session_change_id.as_deref(), Some("3e53248"));
        assert_eq!(back.blobs.unwrap()[0].path, "a.rs");
    }

    #[test]
    fn artifact_ref_session_signals_omitted_when_none() {
        // A ref without the signals must not serialize their keys.
        let r = ArtifactRef {
            id: "sha".into(),
            repo_canonical: None,
            kind: ArtifactKind::Commit,
            git_ref: None,
            sha: "sha".into(),
            authored_at: None,
            author_email: None,
            source_session: None,
            patch_id: None,
            session_change_id: None,
            touched_paths: None,
            blobs: None,
            lines_added: None,
            lines_removed: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("sessionChangeId"));
        assert!(!json.contains("touchedPaths"));
        assert!(!json.contains("blobs"));
    }

    #[test]
    fn session_runtime_roundtrips_camel_case_and_is_omitted_when_none() {
        // The runtime marker serializes under its camelCase wire names and
        // round-trips; absent, neither key reaches the wire.
        let mut s = SessionRollup {
            session_id: "s".into(),
            harness: Harness::ClaudeCode,
            kind: SessionKind::Agent,
            repo_canonical: None,
            identity_email: "e".into(),
            started_at: "t".into(),
            ended_at: None,
            agent_wall_seconds: 1,
            prompts: None,
            branch: None,
            note: None,
            label: None,
            runtime: Some("claude-web".into()),
            runtime_session_ref: Some("cse_01".into()),
            spec: None,
            role: None,
            parent_session: None,
            repos: None,
            workspace_ref: None,
            trigger: None,
            trigger_name: None,
            stats: None,
            workspace_hint: None,
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"runtime\":\"claude-web\""));
        assert!(json.contains("\"runtimeSessionRef\":\"cse_01\""));
        let back: SessionRollup = serde_json::from_str(&json).unwrap();
        assert_eq!(back.runtime.as_deref(), Some("claude-web"));
        assert_eq!(back.runtime_session_ref.as_deref(), Some("cse_01"));

        s.runtime = None;
        s.runtime_session_ref = None;
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("runtime"));
        // And a payload without runtime keys deserializes.
        let old: SessionRollup = serde_json::from_str(&json).unwrap();
        assert_eq!(old.runtime, None);
        assert_eq!(old.runtime_session_ref, None);
    }

    #[test]
    fn billing_summary_envelope_roundtrips_camel_case() {
        let env = BillingSummaryEnvelope {
            schema_version: SCHEMA_VERSION.into(),
            generation: "g".into(),
            device_id: "01J0DEVICE".into(),
            payload: BillingSummaryRequest {
                device_id: "01J0DEVICE".into(),
                sent_at: "2026-07-02T09:00:00Z".into(),
                period: "week".into(),
            },
            sig: "deadbeef".into(),
        };
        let json = serde_json::to_string(&env).unwrap();
        assert!(json.contains("\"schemaVersion\""));
        assert!(json.contains("\"deviceId\""));
        assert!(json.contains("\"sentAt\""));
        assert!(json.contains("\"period\":\"week\""));
        let back: BillingSummaryEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back.payload.period, "week");
        assert_eq!(back.payload.device_id, "01J0DEVICE");
    }
}
