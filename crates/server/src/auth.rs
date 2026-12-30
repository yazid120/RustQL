//! `mysql_native_password`: scramble generation and verification.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustql_engine::sha1::sha1;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh 20-byte challenge of printable ASCII (0x21..=0x7E).
pub fn scramble() -> [u8; 20] {
    let mut out = [0u8; 20];
    let mut i = 0;
    while i < 20 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        h.write_u32(std::process::id());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        h.write_u128(nanos);
        for b in h.finish().to_le_bytes() {
            if i < 20 {
                out[i] = 0x21 + b % 94;
                i += 1;
            }
        }
    }
    out
}

/// Client side: `SHA1(pw) XOR SHA1(scramble ++ SHA1(SHA1(pw)))`; empty for an empty password.
pub fn native_password_response(password: &str, scramble: &[u8; 20]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let stage1 = sha1(password.as_bytes());
    let stage2 = sha1(&stage1);
    let mut buf = scramble.to_vec();
    buf.extend_from_slice(&stage2);
    let mask = sha1(&buf);
    stage1.iter().zip(mask).map(|(a, b)| a ^ b).collect()
}

/// Server side check of a client's auth response.
pub fn native_password_matches(password: &str, scramble: &[u8; 20], response: &[u8]) -> bool {
    if password.is_empty() || response.is_empty() {
        return password.is_empty() && response.is_empty();
    }
    let expected = native_password_response(password, scramble);
    // Constant-time comparison.
    expected.len() == response.len()
        && expected
            .iter()
            .zip(response)
            .fold(0u8, |a, (x, y)| a | (x ^ y))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_password_round_trip() {
        let s = scramble();
        let response = native_password_response("secret", &s);
        assert_eq!(response.len(), 20);
        assert!(native_password_matches("secret", &s, &response));
        assert!(!native_password_matches("other", &s, &response));
        assert!(native_password_matches("", &s, &[]));
        assert!(!native_password_matches("", &s, &response));
        assert!(!native_password_matches("secret", &s, &[]));
    }

    #[test]
    fn native_password_known_vector() {
        // Computed with sha1sum/xxd in the shell from the formula.
        let expected = "487c0fd4f9a24124c5fbec888f83e916106c46ca";
        let r = native_password_response("root", b"0123456789abcdefghij");
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, expected);
        assert!(native_password_matches("root", b"0123456789abcdefghij", &r));
    }

    #[test]
    fn scramble_is_printable_and_varies() {
        let a = scramble();
        let b = scramble();
        assert!(a.iter().chain(&b).all(|c| (0x21..=0x7E).contains(c)));
        assert_ne!(a, b);
    }
}
