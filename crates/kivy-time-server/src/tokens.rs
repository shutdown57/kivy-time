//! Access tokens: `kt_<30 base62 chars><6 base62 chars of crc32c>`.
//! Tokens made before the rename (`loop_…`) are still accepted.
//! The checksum lets secret scanners and the server reject typos without a
//! lookup. The config stores only the sha256 of the token (P9 checks it).

use sha2::{Digest, Sha256};

const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const BODY: usize = 30;
const CHECK: usize = 6;
pub const PREFIX: &str = "kt_";
/// The prefix before the project was renamed: still accepted.
const OLD_PREFIX: &str = "loop_";

fn base62(mut n: u64, width: usize) -> String {
    let mut s = vec![b'0'; width];
    for c in s.iter_mut().rev() {
        *c = ALPHABET[usize::try_from(n % 62).expect("< 62")];
        n /= 62;
    }
    String::from_utf8(s).expect("ascii")
}

/// `n` random base62 characters.
///
/// # Panics
/// The OS random source failed.
#[must_use]
pub fn random(n: usize) -> String {
    let mut body = String::with_capacity(n);
    let mut buf = [0u8; 64];
    while body.len() < n {
        rustix::rand::getrandom(&mut buf, rustix::rand::GetRandomFlags::empty())
            .expect("getrandom");
        // Rejection sampling keeps every character equally likely.
        body.extend(
            buf.iter()
                .filter(|&&b| b < 248)
                .map(|&b| char::from(ALPHABET[usize::from(b % 62)]))
                .take(n - body.len()),
        );
    }
    body
}

/// A new random token.
#[must_use]
pub fn generate() -> String {
    let body = random(BODY);
    let check = base62(u64::from(crc32c::crc32c(body.as_bytes())), CHECK);
    format!("{PREFIX}{body}{check}")
}

/// The token has the right shape and checksum.
#[must_use]
pub fn well_formed(token: &str) -> bool {
    let Some(rest) = token
        .strip_prefix(PREFIX)
        .or_else(|| token.strip_prefix(OLD_PREFIX))
    else {
        return false;
    };
    if rest.len() != BODY + CHECK || !rest.bytes().all(|b| ALPHABET.contains(&b)) {
        return false;
    }
    let (body, check) = rest.split_at(BODY);
    base62(u64::from(crc32c::crc32c(body.as_bytes())), CHECK) == check
}

/// Lowercase hex sha256, as stored in the config.
#[must_use]
pub fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `read`, `write` or `admin`, optionally limited to a key prefix (`read:jobs/`).
///
/// # Errors
/// A message naming the bad scope.
pub fn check_scope(s: &str) -> Result<(), String> {
    let base = s.split_once(':').map_or(s, |(b, _)| b);
    if matches!(base, "read" | "write" | "admin") {
        Ok(())
    } else {
        Err(format!(
            "unknown scope {s:?} (want read, write or admin, optionally :<key prefix>)"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let t = generate();
        assert_eq!(t.len(), PREFIX.len() + BODY + CHECK);
        assert!(well_formed(&t));
        assert_ne!(t, generate());
        // A one-character typo fails the checksum.
        let mut bad = t.clone().into_bytes();
        bad[8] = if bad[8] == b'a' { b'b' } else { b'a' };
        assert!(!well_formed(std::str::from_utf8(&bad).unwrap()));
        assert!(!well_formed("kt_short"));
        let old = format!("loop_{}", &t[PREFIX.len()..]);
        assert!(well_formed(&old), "tokens made before the rename");
        assert_eq!(
            hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(check_scope("read:jobs/").is_ok() && check_scope("root").is_err());
    }
}
