//! Bearer tokens, scopes and per-token rate limits.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use kivy_time_proto::Code;

use super::problem::{ApiError, Result};
use crate::config::Token;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Need {
    Read,
    Write,
    Admin,
}

/// Who is calling: a token's name and scopes. `admin` includes the others.
#[derive(Clone, Debug)]
pub struct Principal {
    pub name: Arc<str>,
    scopes: Vec<(Need, Option<String>)>,
}

impl Principal {
    /// No tokens configured (loopback only): everything is allowed.
    #[must_use]
    pub fn anonymous() -> Self {
        Self {
            name: "anonymous".into(),
            scopes: vec![(Need::Admin, None)],
        }
    }

    fn grants(&self, need: Need) -> impl Iterator<Item = Option<&str>> {
        self.scopes
            .iter()
            .filter(move |(n, _)| *n == need || *n == Need::Admin)
            .map(|(_, p)| p.as_deref())
    }

    /// The key prefixes this caller may read, none covering another; `None`
    /// when it may read every key.
    #[must_use]
    pub fn read_prefixes(&self) -> Option<Vec<&str>> {
        let mut ps: Vec<&str> = Vec::new();
        for p in self.grants(Need::Read) {
            ps.push(p?);
        }
        ps.sort_unstable();
        ps.dedup_by(|b, a| b.starts_with(*a)); // `a` sorts first and covers `b`
        Some(ps)
    }

    /// Allowed on this key.
    #[must_use]
    pub fn can(&self, need: Need, key: &str) -> bool {
        self.grants(need)
            .any(|p| p.is_none_or(|p| key.starts_with(p)))
    }

    /// # Errors
    /// `FORBIDDEN`.
    pub fn need(&self, need: Need, key: &str) -> Result<()> {
        if self.can(need, key) {
            Ok(())
        } else {
            Err(forbidden(need, Some(key)))
        }
    }

    /// Allowed on every key starting with `prefix` (watch / subscription filters).
    ///
    /// # Errors
    /// `FORBIDDEN`.
    pub fn need_prefix(&self, need: Need, prefix: &str) -> Result<()> {
        if self
            .grants(need)
            .any(|p| p.is_none_or(|p| prefix.starts_with(p)))
        {
            Ok(())
        } else {
            Err(forbidden(need, Some(prefix)))
        }
    }

    /// Allowed on every key (admin routes).
    ///
    /// # Errors
    /// `FORBIDDEN`.
    pub fn need_all(&self, need: Need) -> Result<()> {
        if self.grants(need).any(|p| p.is_none()) {
            Ok(())
        } else {
            Err(forbidden(need, None))
        }
    }
}

fn forbidden(need: Need, key: Option<&str>) -> ApiError {
    let n = match need {
        Need::Read => "read",
        Need::Write => "write",
        Need::Admin => "admin",
    };
    ApiError::new(
        Code::Forbidden,
        match key {
            Some(k) => format!("token lacks the {n} scope for {k:?}"),
            None => format!("token lacks an unrestricted {n} scope"),
        },
    )
}

#[derive(Debug)]
struct Entry {
    hash: String,
    principal: Principal,
    rate: f64,
    burst: f64,
}

/// The configured tokens (swapped on reload) and their rate buckets.
#[derive(Debug, Default)]
pub struct Tokens {
    list: arc_swap::ArcSwap<Vec<Entry>>,
    buckets: Mutex<HashMap<Arc<str>, (f64, Instant)>>,
    /// Bumped by every `set`: long-lived logins (RESP) check it per command.
    generation: std::sync::atomic::AtomicU64,
}

impl Tokens {
    #[must_use]
    pub fn new(cfg: &[Token]) -> Self {
        let t = Self::default();
        t.set(cfg);
        t
    }

    /// Replaces the token list (config reload).
    pub fn set(&self, cfg: &[Token]) {
        let list = cfg
            .iter()
            .map(|t| Entry {
                hash: t.sha256.clone(),
                principal: Principal {
                    name: t.name.as_str().into(),
                    scopes: t
                        .scopes
                        .iter()
                        .map(|s| {
                            let (n, p) = s
                                .split_once(':')
                                .map_or((s.as_str(), None), |(n, p)| (n, Some(p.to_owned())));
                            let need = match n {
                                "read" => Need::Read,
                                "write" => Need::Write,
                                _ => Need::Admin, // checked by Config::validate
                            };
                            (need, p)
                        })
                        .collect(),
                },
                rate: f64::from(t.rate_per_sec),
                burst: f64::from(if t.burst == 0 {
                    t.rate_per_sec
                } else {
                    t.burst
                })
                .max(1.0),
            })
            .collect();
        self.list.store(Arc::new(list));
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Changes whenever the token list is replaced.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The caller of a request with this `Authorization` header.
    ///
    /// # Errors
    /// `UNAUTHENTICATED` (no token), `WRONG_CREDENTIALS`, `RATE_LIMITED`.
    pub fn check(&self, header: Option<&str>) -> Result<Principal> {
        let list = self.list.load();
        if list.is_empty() {
            return Ok(Principal::anonymous());
        }
        let Some(tok) = header
            .and_then(|h| h.strip_prefix("Bearer "))
            .map(str::trim)
        else {
            return Err(ApiError::new(Code::Unauthenticated, "missing bearer token"));
        };
        let wrong = || ApiError::new(Code::WrongCredentials, "unknown token");
        if !crate::tokens::well_formed(tok) {
            return Err(wrong());
        }
        let h = crate::tokens::hash(tok);
        // Constant time per comparison; every entry is compared.
        let found = list.iter().fold(None, |acc, e| {
            if ct_eq(e.hash.as_bytes(), h.as_bytes()) {
                Some(e)
            } else {
                acc
            }
        });
        let e = found.ok_or_else(wrong)?;
        if e.rate > 0.0 {
            self.take(e)?;
        }
        Ok(e.principal.clone())
    }

    fn take(&self, e: &Entry) -> Result<()> {
        let mut b = self.buckets.lock().expect("buckets");
        let now = Instant::now();
        let (tokens, last) = b.entry(e.principal.name.clone()).or_insert((e.burst, now));
        *tokens = (*tokens + now.duration_since(*last).as_secs_f64() * e.rate).min(e.burst);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            Ok(())
        } else {
            let wait = ((1.0 - *tokens) / e.rate).ceil();
            let mut err = ApiError::new(
                Code::RateLimited,
                format!(
                    "rate limit of {}/s for token {:?}",
                    e.rate, &*e.principal.name
                ),
            );
            // ponytail: f64 → u64 seconds; waits are tiny.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                err.retry_after = Some(wait.max(1.0) as u64);
            }
            Err(err)
        }
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tok(name: &str, scopes: &[&str], rate: u32) -> (String, Token) {
        let t = crate::tokens::generate();
        let cfg = Token {
            name: name.into(),
            sha256: crate::tokens::hash(&t),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            rate_per_sec: rate,
            burst: 0,
        };
        (format!("Bearer {t}"), cfg)
    }

    #[test]
    fn scopes_and_limits() {
        let (a, ca) = tok("a", &["read:jobs/", "write:jobs/x"], 0);
        let (b, cb) = tok("b", &["admin"], 1);
        let t = Tokens::new(&[ca, cb]);
        let p = t.check(Some(&a)).unwrap();
        assert!(p.can(Need::Read, "jobs/1") && !p.can(Need::Read, "other"));
        assert!(p.can(Need::Write, "jobs/x1") && !p.can(Need::Write, "jobs/y"));
        assert!(
            p.need_prefix(Need::Read, "jobs/a").is_ok() && p.need_prefix(Need::Read, "jo").is_err()
        );
        assert!(p.need_all(Need::Admin).is_err());
        let q = t.check(Some(&b)).unwrap();
        assert!(q.need_all(Need::Read).is_ok());
        // Rate 1/s, burst 1: the second request in a row is limited.
        let e = t.check(Some(&b)).unwrap_err();
        assert_eq!((e.code, e.retry_after), (Code::RateLimited, Some(1)));
        assert_eq!(t.check(None).unwrap_err().code, Code::Unauthenticated);
        assert_eq!(
            t.check(Some("Bearer kt_nope")).unwrap_err().code,
            Code::WrongCredentials
        );
        let other = crate::tokens::generate();
        assert_eq!(
            t.check(Some(&format!("Bearer {other}"))).unwrap_err().code,
            Code::WrongCredentials
        );
        assert!(
            Tokens::new(&[])
                .check(None)
                .unwrap()
                .need_all(Need::Admin)
                .is_ok()
        );
    }
}
