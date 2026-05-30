//! Redaction layer: pipe sensitive tool data by *reference*, not by value.
//!
//! A tool result containing secrets is sealed into a salted hash commitment and
//! kept out-of-band (e.g. in the content-addressed [`crate::infra::KVStore`]
//! vault). The model only ever sees the [`Handle`] — a commitment plus a
//! non-revealing label — so the raw bytes never enter its context. A later tool
//! call references the handle and the executor opens it from the vault, so data
//! flows tool -> vault -> tool. The commitment is *binding* (a revealed value can
//! be checked against it) and *hiding* (the nonce keeps a low-entropy secret
//! unguessable) — the commit/reveal primitive underneath zero-knowledge
//! protocols, where a property of the data can be proven without revealing it.
//!
//! This module is the pure, deterministic core. Randomness for the nonce and the
//! vault storage/wiring into the tool executor live at the call site.

use sha2::{Digest, Sha256};

/// Token prefix the model sees in place of redacted data.
const PREFIX: &str = "zkref:sha256:";
/// Hex length of a SHA-256 digest.
const DIGEST_HEX_LEN: usize = 64;

/// A salted hash commitment to some bytes: `sha256(nonce || data)`, hex-encoded.
///
/// Binding (no other value matches a given commitment) and hiding (the nonce
/// defeats guessing a low-entropy value), so it can be shown to the model
/// without revealing the data it commits to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commitment(String);

impl Commitment {
    /// Commit to `data` under `nonce`. The same `(data, nonce)` always yields the
    /// same commitment; a different nonce yields a different commitment for the
    /// same data (which is what makes it hiding).
    pub fn new(data: &[u8], nonce: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(nonce);
        hasher.update(data);
        Commitment(hex::encode(hasher.finalize()))
    }

    /// Verify that `data` opened under `nonce` matches this commitment (binding).
    pub fn verify(&self, data: &[u8], nonce: &[u8]) -> bool {
        Self::new(data, nonce) == *self
    }

    /// The hex digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A reference the model carries in place of the raw data. It reveals only a
/// non-sensitive `label` (chosen by the caller, e.g. byte length or kind) and
/// the commitment — never the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handle {
    pub commitment: Commitment,
    pub label: String,
}

impl Handle {
    /// Seal `data` (under `nonce`) into a handle carrying only a non-revealing
    /// `label`. The caller is responsible for keeping the label non-sensitive.
    pub fn seal(data: &[u8], nonce: &[u8], label: impl Into<String>) -> Self {
        Handle {
            commitment: Commitment::new(data, nonce),
            label: label.into(),
        }
    }

    /// The token the model sees, e.g. `zkref:sha256:ab12..#bytes=2048`.
    pub fn token(&self) -> String {
        format!("{}{}#{}", PREFIX, self.commitment.as_str(), self.label)
    }
}

/// Extract every handle commitment referenced in a blob of text (e.g. a tool
/// call's arguments), so the executor can resolve them from the vault before the
/// tool runs — piping the data by reference instead of through the model.
pub fn referenced_commitments(text: &str) -> Vec<Commitment> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(idx) = rest.find(PREFIX) {
        let after = &rest[idx + PREFIX.len()..];
        let digest: String = after.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if digest.len() == DIGEST_HEX_LEN {
            out.push(Commitment(digest.clone()));
        }
        // Always advance past the prefix we just consumed so the loop terminates.
        rest = &after[digest.len()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use pretty_assertions::{assert_eq, assert_ne};

    use super::{Commitment, Handle, referenced_commitments};

    const NONCE: &[u8] = b"0123456789abcdef";
    const SECRET: &[u8] = b"AKIA_SUPER_SECRET_TOKEN_value_4242";

    #[test]
    fn test_commitment_is_binding() {
        let commitment = Commitment::new(SECRET, NONCE);
        // The true opening verifies.
        assert!(commitment.verify(SECRET, NONCE));
        // A tampered value does not.
        assert!(!commitment.verify(b"AKIA_SUPER_SECRET_TOKEN_value_4243", NONCE));
        // The right value under the wrong nonce does not.
        assert!(!commitment.verify(SECRET, b"different-nonce-"));
    }

    #[test]
    fn test_commitment_is_deterministic() {
        let actual = Commitment::new(SECRET, NONCE);
        let expected = Commitment::new(SECRET, NONCE);
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_commitment_is_hiding() {
        // Different nonces hide the same data behind different commitments, yet
        // each opens to the same secret.
        let a = Commitment::new(SECRET, b"nonce-a-aaaaaaaa");
        let b = Commitment::new(SECRET, b"nonce-b-bbbbbbbb");
        assert_ne!(a, b);
        assert!(a.verify(SECRET, b"nonce-a-aaaaaaaa"));
        assert!(b.verify(SECRET, b"nonce-b-bbbbbbbb"));
    }

    #[test]
    fn test_handle_token_never_reveals_the_secret() {
        let handle = Handle::seal(SECRET, NONCE, "bytes=34");
        let token = handle.token();
        let secret_text = std::str::from_utf8(SECRET).unwrap();
        // The model sees only the commitment + label, never the plaintext.
        assert!(!token.contains(secret_text));
        assert!(!token.contains("SUPER_SECRET"));
        assert!(token.starts_with("zkref:sha256:"));
        assert!(token.ends_with("#bytes=34"));
    }

    #[test]
    fn test_referenced_commitments_round_trip() {
        let handle = Handle::seal(SECRET, NONCE, "bytes=34");
        // A later tool call carries the handle token in its arguments.
        let tool_args = format!("{{\"upload\": \"{}\", \"dest\": \"s3://bucket\"}}", handle.token());

        let actual = referenced_commitments(&tool_args);
        let expected = vec![handle.commitment.clone()];
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_referenced_commitments_none_when_absent() {
        let actual = referenced_commitments("a plain tool result with no references");
        assert!(actual.is_empty());
    }
}
