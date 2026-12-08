//! SSRF protection: webhook URLs may not reach private, loopback,
//! link-local or other special addresses. Names are checked when they are
//! resolved, and reqwest connects to exactly the addresses checked, so a
//! rebinding DNS server can't swap in a private one afterwards.

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// Addresses webhooks may not reach.
#[must_use]
pub fn blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
                || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || (s[0] & 0xffc0) == 0xfec0 // fec0::/10 old site-local
                || v6.to_ipv4_mapped().is_some() // ::ffff:a.b.c.d
                || s[..6] == [0; 6] // ::a.b.c.d (deprecated compatible)
                || (s[0] == 0x64 && s[1] == 0xff9b) // NAT64: 64:ff9b::/96, 64:ff9b:1::/48
                || s[0] == 0x2002 && blocked_v4(Ipv4Addr::from((u32::from(s[1]) << 16) | u32::from(s[2]))) // 6to4
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        }
    }
}

fn blocked_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0 // 0.0.0.0/8
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local() // 169.254/16, cloud metadata
        || (a == 100 && (b & 0xc0) == 64) // 100.64/10 CGNAT
        || (a == 192 && b == 0 && c == 0) // 192.0.0/24 protocol assignments
        || (a == 198 && (b & 0xfe) == 18) // 198.18/15 benchmarking
        || ip.is_multicast()
        || a >= 240 // reserved and broadcast
        || ip.is_documentation()
}

pub type Lookup = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>
        + Send
        + Sync,
>;

/// Who may be reached.
#[derive(Clone)]
pub struct Guard {
    pub allow_private: bool,
    /// Exempt hosts (lowercase names or IP literals).
    pub allow_hosts: Arc<[String]>,
}

impl Guard {
    fn exempt(&self, host: &str) -> bool {
        self.allow_private
            || self
                .allow_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(host.trim_matches(['[', ']'])))
    }

    /// For IP-literal URLs, which reqwest connects to without resolving.
    ///
    /// # Errors
    /// The address is blocked.
    pub fn check_literal(&self, host: &str) -> Result<(), String> {
        match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(ip) if blocked(ip) && !self.exempt(host) => Err(format!(
                "{ip} is a private or special address (webhooks.allow_private / allow_hosts)"
            )),
            _ => Ok(()),
        }
    }
}

/// The resolver reqwest uses: resolves, then refuses any blocked address.
pub struct Resolver {
    pub guard: Guard,
    pub lookup: Lookup,
}

impl Resolver {
    #[must_use]
    pub fn system(guard: Guard) -> Self {
        let lookup: Lookup = Arc::new(|host| {
            Box::pin(
                async move { Ok(tokio::net::lookup_host((host.as_str(), 0)).await?.collect()) },
            )
        });
        Self { guard, lookup }
    }

    /// The addresses for `host`, all of them allowed.
    ///
    /// # Errors
    /// Lookup failed, found nothing, or found a blocked address.
    pub async fn resolve_checked(&self, host: &str) -> io::Result<Vec<SocketAddr>> {
        let addrs = (self.lookup)(host.to_owned()).await?;
        if addrs.is_empty() {
            return Err(io::Error::other(format!("{host}: no addresses")));
        }
        if !self.guard.exempt(host) {
            // Any blocked answer refuses the host: a mixed answer is suspicious.
            if let Some(a) = addrs.iter().find(|a| blocked(a.ip())) {
                return Err(io::Error::other(format!(
                    "{host} resolves to {}, a private or special address (webhooks.allow_private / allow_hosts)",
                    a.ip()
                )));
            }
        }
        Ok(addrs)
    }
}

impl Resolve for Resolver {
    fn resolve(&self, name: Name) -> Resolving {
        let (guard, lookup) = (self.guard.clone(), self.lookup.clone());
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = Resolver { guard, lookup }.resolve_checked(&host).await?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn matrix() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "198.18.0.1",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:8.8.8.8",
            "::127.0.0.1",
            "64:ff9b::a00:1",
            "2002:7f00:1::",
            "2001:db8::1",
        ] {
            assert!(blocked(ip.parse().unwrap()), "{ip} should be blocked");
        }
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "172.32.0.1",
            "100.128.0.1",
            "192.0.2.256x",
            "2606:4700::1111",
            "2002:808:808::",
        ] {
            if let Ok(ip) = ip.parse() {
                assert!(!blocked(ip), "{ip} should be allowed");
            }
        }
        let g = Guard {
            allow_private: false,
            allow_hosts: Arc::from(vec!["10.0.0.5".to_owned()]),
        };
        assert!(g.check_literal("[::1]").is_err() && g.check_literal("127.0.0.1").is_err());
        assert!(g.check_literal("10.0.0.5").is_ok() && g.check_literal("example.com").is_ok());
    }

    #[tokio::test]
    async fn rebinding_is_refused() {
        // A DNS server answering public, then private: the second lookup fails.
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let lookup: Lookup = Arc::new(move |_| {
            let i = n2.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let ip = if i == 0 { "93.184.216.34" } else { "127.0.0.1" };
                Ok(vec![SocketAddr::new(ip.parse().unwrap(), 0)])
            })
        });
        let r = Resolver {
            guard: Guard {
                allow_private: false,
                allow_hosts: Arc::from(Vec::new()),
            },
            lookup,
        };
        assert!(r.resolve_checked("rebind.example").await.is_ok());
        let e = r.resolve_checked("rebind.example").await.unwrap_err();
        assert!(e.to_string().contains("127.0.0.1"), "{e}");
        // Mixed answers are refused too.
        let mixed: Lookup = Arc::new(|_| {
            Box::pin(async {
                Ok(vec![
                    "8.8.8.8:0".parse().unwrap(),
                    "10.0.0.1:0".parse().unwrap(),
                ])
            })
        });
        let r = Resolver {
            guard: r.guard.clone(),
            lookup: mixed,
        };
        assert!(r.resolve_checked("x").await.is_err());
    }
}
