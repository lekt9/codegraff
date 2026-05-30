//! Integration test for the redaction (zk-pipe) primitive.
//!
//! Runs as a separate test binary linking only the `forge_app` lib, so it
//! executes even while the crate's in-module unit-test build is blocked by
//! unrelated pre-existing code. Proves the real public API by running it.

use forge_app::redaction::{Commitment, Handle, referenced_commitments};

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
