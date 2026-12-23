//! Guards on `contract/testdata/signing-vector.json`, the cross-language signing
//! vectors (see `cli/core/src/bin/sign_vector.rs`): they cover the bytes JCS
//! canonicalizers disagree on, every case reads as the file says, and
//! regenerating them reproduces the file.

use dira_contract::AttestationBatch;
use dira_core::signing::{canonical_bytes, verify_payload, SigningPurpose};
use std::path::PathBuf;

fn vector_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contract/testdata/signing-vector.json")
}

fn vector_bytes() -> Vec<u8> {
    std::fs::read(vector_path()).expect("read signing-vector.json")
}

#[test]
fn vector_contains_non_ascii() {
    let bytes = vector_bytes();
    assert!(
        bytes.iter().any(|&b| b > 0x7F),
        "signing-vector.json is pure ASCII — it cannot prove the Rust producer and \
         the TypeScript consumer agree on JCS string escaping, which is exactly \
         where two independent canonicalizers are most likely to diverge"
    );

    let json: serde_json::Value =
        serde_json::from_slice(&bytes).expect("signing-vector.json is valid JSON");
    let flat = json.to_string();

    assert!(
        flat.contains('\u{0441}') || flat.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
        "vector must carry a Cyrillic character (2-byte UTF-8 case)"
    );
    assert!(
        flat.chars().any(|c| (c as u32) > 0xFFFF),
        "vector must carry a non-BMP character (e.g. an emoji), which forces a \
         surrogate pair in any JS-based JCS canonicalizer"
    );
    assert!(
        flat.contains('\u{FFFD}'),
        "vector must carry U+FFFD (the lossy-decode replacement character)"
    );
}

/// Every case in the file, the bad ones included, reads here as the file says.
#[test]
fn every_case_verifies_as_it_says() {
    let v: serde_json::Value = serde_json::from_slice(&vector_bytes()).unwrap();
    let purpose = |name: &str| {
        SigningPurpose::ALL
            .into_iter()
            .find(|p| sign_vector_bin::purpose_name(*p) == name)
            .unwrap_or_else(|| panic!("unknown purpose {name}"))
    };
    let str = |v: &serde_json::Value| v.as_str().unwrap().to_string();
    let (mut good, mut bad) = (0, 0);
    for c in v["cases"].as_array().unwrap() {
        let valid = c["valid"].as_bool().unwrap();
        assert_eq!(
            verify_payload(
                purpose(&str(&c["purpose"])),
                &str(&v["publicKey"]),
                &str(&c["sig"]),
                &c["payload"],
            )
            .unwrap(),
            valid,
            "{}",
            c["name"]
        );
        assert_eq!(
            str(&c["canonical"]).as_bytes(),
            canonical_bytes(&c["payload"]).unwrap()
        );
        *(if valid { &mut good } else { &mut bad }) += 1;
    }
    assert_eq!((good, bad), (7, 18));

    let p = &v["newKeyProof"];
    let new_key = str(&p["publicKey"]);
    assert_eq!(p["payload"]["newPublicKey"]["key"], new_key);
    assert!(verify_payload(
        purpose(&str(&p["purpose"])),
        &new_key,
        &str(&p["sig"]),
        &p["payload"]
    )
    .unwrap());

    // The typed batch signs the same bytes as the JSON in the file.
    let batch: AttestationBatch = serde_json::from_value(v["cases"][0]["payload"].clone()).unwrap();
    assert_eq!(
        canonical_bytes(&batch).unwrap(),
        str(&v["cases"][0]["canonical"]).as_bytes()
    );
}

#[test]
fn vector_is_not_stale() {
    // Mirrors CI's drift gate (`just vector` + diff) locally: regenerate the
    // exact payload `sign_vector` builds, sign it with the same fixed seed, and
    // assert the JSON produced matches the file on disk byte-for-byte.
    let bytes = vector_bytes();
    let on_disk: serde_json::Value =
        serde_json::from_slice(&bytes).expect("signing-vector.json is valid JSON");

    let regenerated = sign_vector_bin::build_vector();

    assert_eq!(
        regenerated, on_disk,
        "signing-vector.json is stale — regenerate it with `just vector` \
         (never hand-edit; see contract-sync skill)"
    );
}

// Load the actual `sign_vector` binary source as a module so this test
// exercises the exact same `build_vector()` the `just vector` / CI drift gate
// runs, rather than a hand-copied duplicate that could silently drift from it.
#[path = "../src/bin/sign_vector.rs"]
mod sign_vector_bin;
