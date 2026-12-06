//! Standard Webhooks signatures: `v1,<base64 HMAC-SHA256(key, "{id}.{ts}.{body}")>`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// The HMAC key of a `whsec_<base64>` secret.
///
/// # Errors
/// No `whsec_` prefix, bad base64, or a key outside 24–64 bytes.
pub fn key(secret: &str) -> Result<Vec<u8>, String> {
    let b = secret
        .strip_prefix("whsec_")
        .ok_or("secrets look like whsec_<base64>")?;
    let k = STANDARD
        .decode(b)
        .map_err(|e| format!("secret: bad base64: {e}"))?;
    if !(24..=64).contains(&k.len()) {
        return Err(format!("secret: {} bytes, want 24 to 64", k.len()));
    }
    Ok(k)
}

/// The `webhook-signature` value: one `v1,` signature per key, space-separated.
#[must_use]
pub fn sign(keys: &[Vec<u8>], id: &str, ts: i64, body: &[u8]) -> String {
    keys.iter()
        .map(|k| {
            let mut m = Hmac::<Sha256>::new_from_slice(k).expect("any key length");
            m.update(format!("{id}.{ts}.").as_bytes());
            m.update(body);
            format!("v1,{}", STANDARD.encode(m.finalize().into_bytes()))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_vector() {
        // The test vector of the Standard Webhooks / Svix libraries.
        let k = key("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw").unwrap();
        let sig = sign(
            std::slice::from_ref(&k),
            "msg_p5jXN8AQM9LWM0D4loKWxJek",
            1_614_265_330,
            br#"{"test": 2432232314}"#,
        );
        assert_eq!(sig, "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=");
        let two = sign(&[k.clone(), k], "i", 1, b"");
        assert_eq!(two.split(' ').count(), 2);
        assert!(key("MfKQ").is_err() && key("whsec_!!").is_err() && key("whsec_AAAA").is_err());
    }
}
