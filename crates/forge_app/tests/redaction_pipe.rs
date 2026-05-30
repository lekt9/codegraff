//! Integration test for the redaction (zk-pipe) primitive.
//!
//! Runs as a separate test binary linking only the `forge_app` lib, so it
//! executes even while the crate's in-module unit-test build is blocked by
//! unrelated pre-existing code. Proves the real public API by running it.

use forge_app::redaction::{Commitment, Handle, RedactionVault, referenced_commitments};
use serde_json::json;

const NONCE: &[u8] = b"0123456789abcdef";
const SECRET: &[u8] = b"AKIA_SUPER_SECRET_TOKEN_value_4242";

#[test]
fn commitment_binds_and_hides() {
    let commitment = Commitment::new(SECRET, NONCE);
    // Binding: only the true opening verifies.
    assert!(commitment.verify(SECRET, NONCE));
    assert!(!commitment.verify(b"tampered-value", NONCE));
    // Hiding: a different nonce gives a different commitment for the same data.
    assert_ne!(commitment, Commitment::new(SECRET, b"another-nonce-16"));
}

#[test]
fn handle_pipes_data_by_reference_without_revealing_it() {
    // A tool produced a secret; seal it into a handle the model can carry.
    let handle = Handle::seal(SECRET, NONCE, "bytes=34");
    let token = handle.token();

    // The model only ever sees the commitment + a non-revealing label.
    let secret_text = std::str::from_utf8(SECRET).unwrap();
    assert!(!token.contains(secret_text));
    assert!(token.starts_with("zkref:sha256:"));

    // A later tool call references the handle; the executor recovers the
    // commitment to resolve the data from the vault — piping by reference.
    let tool_args = format!("{{\"upload\":\"{}\"}}", token);
    let referenced = referenced_commitments(&tool_args);
    assert_eq!(referenced, vec![handle.commitment.clone()]);

    // The recovered commitment still binds to the real bytes (vault open + verify).
    assert!(referenced[0].verify(SECRET, NONCE));
}

#[test]
fn vault_reuses_a_credential_by_reference() {
    let vault = RedactionVault::new();
    let credential = b"sk-live-CREDENTIAL-do-not-leak";

    // A secrets source seals the credential; the model only ever sees the handle.
    let handle = vault.seal(credential, "bytes=30");
    let token = handle.token();
    assert!(!token.contains("CREDENTIAL"));

    // The vault opens the handle back to the real bytes (binding re-verified).
    assert_eq!(vault.open(&handle.commitment).unwrap(), credential);

    // A later tool call carries the handle; the executor resolves it to the real
    // value before the tool runs — the credential is reused without ever being
    // revealed to the model.
    let args = format!("curl -H 'Authorization: Bearer {}' https://api", token);
    let resolved = vault.resolve(&args);
    assert!(resolved.contains("Bearer sk-live-CREDENTIAL-do-not-leak"));
    assert!(!resolved.contains("zkref:"));
}

#[test]
fn vault_resolve_json_preserves_structure_and_leaves_unknown_handles() {
    let vault = RedactionVault::new();
    let handle = vault.seal(b"VALUE42", "bytes=7");

    // Unknown handle (not in this vault) is left untouched.
    let unknown = format!("zkref:sha256:{}#bytes=1", "a".repeat(64));
    assert_eq!(vault.resolve(&unknown), unknown);

    // JSON structure preserved; only the matching string leaf is resolved.
    let args = json!({ "cmd": format!("echo {}", handle.token()), "count": 1 });
    let resolved = vault.resolve_json(&args);
    assert_eq!(resolved["cmd"], json!("echo VALUE42"));
    assert_eq!(resolved["count"], json!(1));
}
