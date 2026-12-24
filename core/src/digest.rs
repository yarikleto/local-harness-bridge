//! Stable content identifiers. Worktree directory names contain these digests, so the output must not change.
use sha2::{Digest, Sha256};

/// SHA-256 as 64 lowercase hexadecimal characters.
pub(crate) fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_matches_the_published_vector_with_leading_zeros() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
