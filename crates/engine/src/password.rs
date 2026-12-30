//! `mysql.user.authentication_string` hashes (`mysql_native_password`).

use crate::sha1::sha1;

/// `""` for an empty password, else `*` + upper-case hex of SHA1(SHA1(pw)).
pub fn hash_password(pw: &str) -> String {
    if pw.is_empty() {
        return String::new();
    }
    let stage2 = sha1(&sha1(pw.as_bytes()));
    let mut out = String::from("*");
    for b in stage2 {
        out.push_str(&format!("{b:02X}"));
    }
    out
}

fn parse_hash(hash: &str) -> Option<[u8; 20]> {
    let hex = hash.strip_prefix('*')?;
    if hex.len() != 40 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 20];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Server side check of a client's auth response against a stored hash.
pub fn native_matches_hash(hash: &str, scramble: &[u8; 20], response: &[u8]) -> bool {
    if hash.is_empty() {
        return response.is_empty();
    }
    let Some(stage2) = parse_hash(hash) else {
        return false;
    };
    if response.len() != 20 {
        return false;
    }
    let mut buf = scramble.to_vec();
    buf.extend_from_slice(&stage2);
    let mask = sha1(&buf);
    let mut stage1 = [0u8; 20];
    for i in 0..20 {
        stage1[i] = response[i] ^ mask[i];
    }
    let check = sha1(&stage1);
    check.iter().zip(&stage2).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha1::sha1;

    fn client_response(pw: &str, s: &[u8; 20]) -> Vec<u8> {
        if pw.is_empty() {
            return Vec::new();
        }
        let stage1 = sha1(pw.as_bytes());
        let stage2 = sha1(&stage1);
        let mut buf = s.to_vec();
        buf.extend_from_slice(&stage2);
        let mask = sha1(&buf);
        stage1.iter().zip(mask).map(|(a, b)| a ^ b).collect()
    }

    #[test]
    fn hash_password_matches_mysql() {
        assert_eq!(
            hash_password("root"),
            "*81F5E21E35407D884A6CD4A731AEBFB6AF209E1B"
        );
        assert_eq!(hash_password(""), "");
    }

    #[test]
    fn native_matches_hash_round_trip() {
        let s = *b"0123456789abcdefghij";
        let h = hash_password("pw");
        assert!(native_matches_hash(&h, &s, &client_response("pw", &s)));
        assert!(!native_matches_hash(&h, &s, &client_response("other", &s)));
        assert!(!native_matches_hash(&h, &s, &[]));
        assert!(native_matches_hash("", &s, &[]));
        assert!(!native_matches_hash("", &s, &client_response("pw", &s)));
        assert!(!native_matches_hash(
            "garbage",
            &s,
            &client_response("pw", &s)
        ));
        assert!(!native_matches_hash("*zz", &s, &[1; 20]));
    }
}
