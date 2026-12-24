//! Emit the deterministic cross-language signing vectors:
//! `contract/testdata/signing-vector.json`.
//!
//! Another implementation checks itself against them. Every case names the
//! `purpose` whose context to verify under, the `payload`, its canonical bytes
//! and a signature, and says whether it is `valid`. A verifier must agree on
//! every one, the bad ones included.
//!
//! What this proves here: CI regenerates the file and diffs it, and
//! `cli/core/tests/signing_vector.rs` runs every case through
//! [`dira_core::signing::verify_payload`]. The payloads carry Cyrillic, a
//! non-BMP emoji, U+FFFD and a float that needs shortest-round-trip formatting,
//! the places where two RFC 8785 implementations most likely differ.
//!
//! The working group's own vector for the algorithm is beside it, in
//! `rfc10073-mldsa65-ed25519.json`.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use dira_contract::device::{ClaimCredential, ClaimRequest, LoginFinishRequest};
use dira_contract::signing::{self, SigningPurpose};
use dira_contract::{
    AttestationBatch, BillingSummaryRequest, Harness, Interval, KnowledgeBatch, PresencePing,
    RotateKeyRequest, SessionKind, SessionRollup,
};
use dira_core::signing::{canonical_bytes, DeviceKey};
use serde_json::{json, Value};

// The secrets are the bytes 0..64 and 64..128. Test keys, published on purpose.
fn key(first: u8) -> DeviceKey {
    let secret: [u8; signing::SECRET_KEY_BYTES] = std::array::from_fn(|i| first + i as u8);
    DeviceKey::from_secret_bytes(&secret)
}

const DEVICE_ID: &str = "01TESTDEVICE000000000000000";

/// One signed case.
struct Case {
    name: &'static str,
    /// The purpose to verify under.
    purpose: SigningPurpose,
    /// The purpose it was signed for; another one than `purpose` is a bad case.
    signed_for: SigningPurpose,
    valid: bool,
    payload: Value,
    signed: Value,
    edit: Edit,
}

/// How a case damages the signature.
type Edit = fn(Vec<u8>, &Vectors) -> Vec<u8>;

/// What the edits need besides the signature itself.
struct Vectors {
    /// The same message signed by the other key.
    foreign: Vec<u8>,
}

const N: usize = signing::MLDSA_SIGNATURE_BYTES;

/// Build the exact JSON `main` prints. `cli/core/tests/signing_vector.rs` loads
/// this file as a module and calls it, so the test and the fixture have one
/// source.
pub fn build_vector() -> Value {
    let (key, other) = (key(0), key(64));
    let same = |sig: Vec<u8>, _: &Vectors| sig;

    let batch = serde_json::to_value(batch()).unwrap();
    let payloads: Vec<(&'static str, SigningPurpose, Value)> = vec![
        ("batch", SigningPurpose::Batch, batch.clone()),
        (
            "knowledge",
            SigningPurpose::Knowledge,
            serde_json::to_value(KnowledgeBatch {
                batch_id: "kb-1".into(),
                device_id: DEVICE_ID.into(),
                generated_at: "2026-06-27T10:00:00Z".into(),
                tier: "metadata".into(),
                decisions: vec![dira_contract::KnowledgeDecision {
                    repo_canonical: "github.com/acme/api".into(),
                    id: "D-0002".into(),
                    status: Some("active".into()),
                    path: ".zavet/decisions/D-0002-example.md".into(),
                    links: vec![dira_contract::KnowledgeLink {
                        kind: "supersedes".into(),
                        to: "D-0001".into(),
                    }],
                    ..Default::default()
                }],
                specs: vec![],
                trailer_refs: vec![],
                guard_events: vec![],
                repo_stats: vec![],
                loop_lints: vec![],
            })
            .unwrap(),
        ),
        (
            "presence",
            SigningPurpose::Presence,
            serde_json::to_value(PresencePing {
                device_id: DEVICE_ID.into(),
                sent_at: "2026-06-27T10:00:00Z".into(),
                sessions: vec![],
                presence_ttl_secs: Some(75),
            })
            .unwrap(),
        ),
        (
            "billing_summary",
            SigningPurpose::BillingSummary,
            serde_json::to_value(BillingSummaryRequest {
                device_id: DEVICE_ID.into(),
                sent_at: "2026-06-27T10:00:00Z".into(),
                period: "week".into(),
            })
            .unwrap(),
        ),
        (
            "rotate_key",
            SigningPurpose::RotateKey,
            serde_json::to_value(RotateKeyRequest {
                device_id: DEVICE_ID.into(),
                new_public_key: other.public_key(),
                rotated_at: "2026-06-27T10:00:00Z".into(),
            })
            .unwrap(),
        ),
        (
            "claim",
            SigningPurpose::Claim,
            serde_json::to_value(ClaimRequest {
                credential: ClaimCredential::LinkCode {
                    value: "TEST-CODE".into(),
                },
                public_key: key.public_key(),
                client_nonce: "01TESTNONCE0000000000000000".into(),
                sent_at: "2026-06-27T10:00:00Z".into(),
                label: Some("лаптоп".into()),
                client: None,
            })
            .unwrap(),
        ),
        (
            "login_finish",
            SigningPurpose::LoginFinish,
            serde_json::to_value(LoginFinishRequest {
                device_code: "test-device-code".into(),
                challenge: "test-challenge".into(),
                public_key: key.public_key(),
            })
            .unwrap(),
        ),
    ];

    let mut cases: Vec<Case> = payloads
        .iter()
        .map(|(name, purpose, payload)| Case {
            name,
            purpose: *purpose,
            signed_for: *purpose,
            valid: true,
            payload: payload.clone(),
            signed: payload.clone(),
            edit: same,
        })
        .collect();

    // Cross-purpose: each payload with a signature made for something else.
    for (name, payload, signed_for, purpose) in [
        (
            "presence_used_as_batch",
            0,
            SigningPurpose::Presence,
            SigningPurpose::Batch,
        ),
        (
            "batch_used_as_presence",
            2,
            SigningPurpose::Batch,
            SigningPurpose::Presence,
        ),
        (
            "batch_used_as_rotate_key",
            4,
            SigningPurpose::Batch,
            SigningPurpose::RotateKey,
        ),
        (
            "new_key_proof_used_as_rotate_key",
            4,
            SigningPurpose::RotateKeyNew,
            SigningPurpose::RotateKey,
        ),
        (
            "login_finish_used_as_claim",
            5,
            SigningPurpose::LoginFinish,
            SigningPurpose::Claim,
        ),
        (
            "claim_used_as_login_finish",
            6,
            SigningPurpose::Claim,
            SigningPurpose::LoginFinish,
        ),
    ] {
        cases.push(Case {
            name,
            purpose,
            signed_for,
            valid: false,
            payload: payloads[payload].2.clone(),
            signed: payloads[payload].2.clone(),
            edit: same,
        });
    }

    // The rest use the small presence payload, so the file stays readable.
    let ping = payloads[2].2.clone();
    let mut later = ping.clone();
    later["sentAt"] = json!("2026-06-27T10:00:01Z");
    let edits: [(&'static str, Edit); 10] = [
        ("flipped_bit_in_mldsa_part", |mut s, _| {
            s[100] ^= 1;
            s
        }),
        ("flipped_bit_in_ed25519_part", |mut s, _| {
            s[N + 10] ^= 1;
            s
        }),
        ("mldsa_part_only", |s, _| s[..N].to_vec()),
        ("ed25519_part_only", |s, _| s[N..].to_vec()),
        ("ed25519_part_zeroed", |mut s, _| {
            s[N..].fill(0);
            s
        }),
        ("mldsa_part_zeroed", |mut s, _| {
            s[..N].fill(0);
            s
        }),
        ("mldsa_part_from_another_key", |s, v| {
            [&v.foreign[..N], &s[N..]].concat()
        }),
        ("ed25519_part_from_another_key", |s, v| {
            [&s[..N], &v.foreign[N..]].concat()
        }),
        ("one_byte_short", |s, _| s[..s.len() - 1].to_vec()),
        ("one_byte_long", |s, _| [&s[..], &[0]].concat()),
    ];
    let ping_case = |name, payload: &Value, edit| Case {
        name,
        purpose: SigningPurpose::Presence,
        signed_for: SigningPurpose::Presence,
        valid: false,
        payload: payload.clone(),
        signed: ping.clone(),
        edit,
    };
    cases.push(ping_case("changed_payload", &later, same));
    cases.push(ping_case("signed_by_another_key", &ping, |_, v| {
        v.foreign.clone()
    }));
    for (name, edit) in edits {
        cases.push(ping_case(name, &ping, edit));
    }

    let cases: Vec<Value> = cases
        .into_iter()
        .map(|c| {
            let sign = |k: &DeviceKey| {
                let sig = k.sign_payload_deterministic(c.signed_for, &c.signed);
                B64.decode(sig.expect("sign")).expect("base64")
            };
            let vectors = Vectors {
                foreign: sign(&other),
            };
            let canonical = canonical_bytes(&c.payload).expect("canonicalize");
            json!({
                "name": c.name,
                "purpose": purpose_name(c.purpose),
                "valid": c.valid,
                "payload": c.payload,
                "canonical": String::from_utf8(canonical).expect("JSON is UTF-8"),
                "sig": B64.encode((c.edit)(sign(&key), &vectors)),
            })
        })
        .collect();

    let contexts: serde_json::Map<String, Value> = SigningPurpose::ALL
        .iter()
        .map(|p| (purpose_name(*p), json!(p.context())))
        .collect();
    // The second signature of a rotation is by the new key.
    let rotation = &payloads[4].2;
    json!({
        "algorithm": {
            "name": signing::ALGORITHM,
            "id": signing::ALGORITHM_ID,
            "oid": signing::ALGORITHM_OID,
            "spec": signing::ALGORITHM_SPEC,
            "prefix": String::from_utf8_lossy(signing::PREFIX),
            "label": String::from_utf8_lossy(signing::LABEL),
            "publicKeyBytes": signing::PUBLIC_KEY_BYTES,
            "signatureBytes": signing::SIGNATURE_BYTES,
            "secretKeyBytes": signing::SECRET_KEY_BYTES,
        },
        "contexts": contexts,
        "secretKey": key.secret_base64(),
        "publicKey": key.public_base64(),
        "fingerprint": key.fingerprint(),
        "cases": cases,
        "newKeyProof": {
            "secretKey": other.secret_base64(),
            "publicKey": other.public_base64(),
            "fingerprint": other.fingerprint(),
            "purpose": purpose_name(SigningPurpose::RotateKeyNew),
            "payload": rotation,
            "sig": other
                .sign_payload_deterministic(SigningPurpose::RotateKeyNew, rotation)
                .expect("sign"),
        },
    })
}

/// `dira/v1/rotate-key` reads `rotate_key` in the file.
pub fn purpose_name(p: SigningPurpose) -> String {
    p.context().trim_start_matches("dira/v1/").replace('-', "_")
}

// Every value below is synthetic on purpose, and must stay that way: this
// fixture is attached as an asset to every GitHub release and is vendored by
// the cloud repo, so anything in it is public and permanent with no retraction
// path. `example.com` is reserved by RFC 2606 §3 — it can never be registered,
// so the address can never route or be harvested. Never substitute a real
// address here, personal or corporate; the value only exists to make the JCS
// byte stream non-trivial and carries no information. The Cyrillic strings are
// generic dictionary words ("meeting", "review", "test"), never anything
// personal, and the note below folds in an emoji and U+FFFD purely to force
// the surrogate-pair / replacement-character escaping paths.

fn batch() -> AttestationBatch {
    AttestationBatch {
        batch_id: "01TESTBATCH0000000000000000".to_string(),
        device_id: "01TESTDEVICE000000000000000".to_string(),
        generated_at: "2026-06-27T10:00:00Z".to_string(),
        intervals: vec![Interval {
            id: "01INTERVAL00000000000000000".to_string(),
            repo_canonical: Some("github.com/dodi-smart/dira".to_string()),
            identity_email: "dev@example.com".to_string(),
            started_at: "2026-06-27T09:00:00Z".to_string(),
            ended_at: "2026-06-27T09:45:00Z".to_string(),
            human_seconds: 2700,
            activity: Some("среща".to_string()),
            source_session: "01SESSION000000000000000000".to_string(),
            meeting_id: Some("01MEETING000000000000000000".to_string()),
        }],
        sessions: vec![SessionRollup {
            session_id: "01SESSION000000000000000000".to_string(),
            harness: Harness::ClaudeCode,
            kind: SessionKind::Agent,
            repo_canonical: Some("github.com/dodi-smart/dira".to_string()),
            identity_email: "dev@example.com".to_string(),
            started_at: "2026-06-27T09:00:00Z".to_string(),
            ended_at: Some("2026-06-27T09:45:00Z".to_string()),
            agent_wall_seconds: 2700,
            prompts: None,
            // `branch`/`note`/`label` are populated on purpose (not omitted, as
            // they used to be) to exercise non-ASCII JCS escaping — see the
            // module doc.
            branch: Some("feat/тест".to_string()),
            note: Some(
                "преглед на сесията 📝 — transcript decode had a stray \u{FFFD} byte".to_string(),
            ),
            label: Some("ревю".to_string()),
            runtime: Some("claude-web".to_string()),
            runtime_session_ref: Some("cse_01RUNTIME00000000000000000".to_string()),
            spec: Some("openspec:add-csv-import".to_string()),
            // (A real orchestrator omits `repoCanonical`; the vector only cares
            // about encoding.)
            role: Some(dira_contract::SessionRole::Orchestrator),
            parent_session: Some("01PARENT0000000000000000000".to_string()),
            repos: Some(vec![
                "github.com/dodi-smart/dira".to_string(),
                "github.com/dodi-smart/dira-cloud".to_string(),
            ]),
            workspace_ref: Some("9f86d081884c7d65".to_string()),
            trigger: Some(dira_contract::SessionTrigger::Scheduled),
            trigger_name: Some("dodi-smart-triage-refresh".to_string()),
            stats: Some(dira_contract::SessionStats {
                tool_calls: dira_contract::ToolCalls {
                    read: 12,
                    edit: 4,
                    shell: 3,
                    mcp: 1,
                    ..Default::default()
                },
                files_touched: Some(5),
                agent_lines_added: Some(120),
                agent_lines_removed: Some(18),
                subagents: 1,
                compactions: Some(1),
                permission_prompts: 2,
                approval_wait_seconds: 41,
                test_runs: Some(dira_contract::TestRuns {
                    passed: 2,
                    failed: 1,
                }),
            }),
            workspace_hint: Some("ws_01HZYX".into()),
        }],
        token_usage: vec![dira_contract::TokenUsage {
            id: "01TOKENUSAGE000000000000000".to_string(),
            request_id: Some("req_01TESTREQUEST".to_string()),
            session_id: "01SESSION000000000000000000".to_string(),
            repo_canonical: Some("github.com/dodi-smart/dira".to_string()),
            model: "claude-opus-5-5".to_string(),
            input: 1200,
            output: 3400,
            cache_read: 90000,
            cache_create: 5000,
            cache_create_1h: 3000,
            est_cost_usd: Some(0.30000000000000004),
            at: "2026-06-27T09:12:00Z".to_string(),
        }],
        artifacts: vec![],
        seq: 7,
        prev_batch_hash: "5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef".into(),
        chain_epoch: 1,
        client: Some(dira_contract::ClientInfo {
            version: "1.0.0".into(),
            channel: Some("stable".into()),
            os: "macos".into(),
            arch: "aarch64".into(),
        }),
        capture_health: Some(dira_contract::CaptureHealth {
            spooled: 3,
            spilled: 1,
            dropped: 0,
            quarantined: 0,
            hook_failures: Some(4),
        }),
        day_rollups: vec![dira_contract::DayRollup {
            day: "2026-11-09".into(),
            repo_canonical: Some("github.com/acme/api".into()),
            workspace_hint: Some("ws_01HZYX".into()),
            human_seconds: 3600,
            agent_wall_seconds: 5400,
            sessions: 2,
            prompts: 14,
            commits: 3,
            tokens: vec![dira_contract::DayTokens {
                model: "claude-opus-5-5".into(),
                input: 1200,
                output: 3400,
                cache_read: 90000,
                cache_create: 5000,
            }],
            // A float that needs shortest-round-trip formatting: JCS parity on
            // signed f64 values is the riskiest part of cross-language
            // verification.
            est_cost_usd: Some(0.30000000000000004),
            interval_count: 4,
            interval_digest: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
                .into(),
            revision: 0,
        }],
        meetings: vec![dira_contract::Meeting {
            id: "01MEETING000000000000000000".into(),
            version: 2,
            started_at: "2026-06-27T09:00:00Z".into(),
            ended_at: "2026-06-27T09:45:00Z".into(),
            state: dira_contract::MeetingState::Confirmed,
            source: dira_contract::MeetingSource::Device,
            confidence: dira_contract::MeetingConfidence::High,
            provider_class: dira_contract::ProviderClass::Teams,
            evidence: vec![
                dira_contract::MeetingEvidence::Capture,
                dira_contract::MeetingEvidence::Output,
            ],
            calendar: Some(dira_contract::CalendarFacts {
                attendee_bucket: dira_contract::AttendeeBucket::ThreeToFive,
                recurring: true,
                series_key: Some(
                    "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae".into(),
                ),
                external: true,
            }),
            attribution: Some(dira_contract::MeetingAttribution {
                project_ref: Some("prj_01HZYX".into()),
                client_ref: None,
                repo_canonical: None,
                method: dira_contract::AttributionMethod::Series,
            }),
            engaged_during_meeting_seconds: 240,
        }],
        windows: vec![dira_contract::BatchWindow {
            started_at: "2026-06-27T09:00:00Z".into(),
            ended_at: "2026-06-27T10:00:00Z".into(),
        }],
    }
}

// `#[allow(dead_code)]`: this file is also loaded as a module by
// `cli/core/tests/signing_vector.rs`, where `main` itself is never invoked.
#[allow(dead_code)]
fn main() {
    let out = build_vector();
    println!("{}", serde_json::to_string_pretty(&out).expect("serialize"));
}
