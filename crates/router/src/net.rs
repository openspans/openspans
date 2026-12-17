// Imported from darkfiber pr979 (482d63b) crates/router/src/lib.rs: addr_allowed, url_allowed, Guard, http.
//! Where a destination may be: no private address unless its config allows it, judged at
//! connect (so a name that later resolves to an internal address is not reached either).
use anyhow::{Context, Result, bail, ensure};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

/// `10.0.0.0/8` or `2001:db8::/32` as an address and its prefix length (a bare address is a host).
pub fn parse_cidr(s: &str) -> Result<(IpAddr, u8)> {
    let (ip, len) = s.split_once('/').unwrap_or((s, ""));
    let ip: IpAddr = ip
        .trim()
        .parse()
        .with_context(|| format!("{s:?}: not a CIDR"))?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let len = match len {
        "" => max,
        l => l
            .parse::<u8>()
            .ok()
            .filter(|l| *l <= max)
            .with_context(|| format!("{s:?}: not a CIDR"))?,
    };
    Ok((ip, len))
}

/// Whether `ip` is in the network `net` (an IPv4-mapped IPv6 address is the IPv4 one).
pub fn cidr_contains((net, len): (IpAddr, u8), ip: IpAddr) -> bool {
    let bits = |ip: IpAddr| match ip {
        IpAddr::V4(a) => (u128::from(u32::from(a)), 32u8),
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(v4) => (u128::from(u32::from(v4)), 32),
            None => (u128::from(a), 128),
        },
    };
    let ((n, nb), (x, xb)) = (bits(net), bits(ip));
    nb == xb && (len == 0 || (n ^ x) >> (nb - len) == 0)
}

/// Whether a destination may be reached at `ip`: a public address, or any with `allow_private`.
pub fn addr_allowed(ip: IpAddr, allow_private: bool) -> bool {
    if allow_private {
        return true;
    }
    // (an IPv6 address that reaches an IPv4 one is that one's: mapped, NAT64's well-known
    // prefix, 6to4, IPv4-compatible; NAT64's local-use prefix leads where the network says)
    let ip = match ip {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let v4 = |hi: u16, lo: u16| {
                let [a, b] = hi.to_be_bytes();
                let [c, d] = lo.to_be_bytes();
                IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d))
            };
            match s {
                [0x64, 0xff9b, 1, ..] => return false,
                [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => v4(hi, lo),
                [0x2002, hi, lo, ..] => v4(hi, lo),
                [0, 0, 0, 0, 0, 0, hi, lo] if (hi, lo) > (0, 1) => v4(hi, lo),
                _ => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            }
        }
        v4 => v4,
    };
    match ip {
        IpAddr::V4(a) => {
            let [x, y, ..] = a.octets();
            !(a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_unspecified()
                || a.is_broadcast()
                || a.is_multicast()
                || a.is_documentation()
                || x == 0
                || (x == 192 && y == 0 && a.octets()[2] == 0) // IETF protocol assignments
                || (x == 100 && (64..128).contains(&y)) // shared address space (CGNAT)
                || (x == 198 && (18..20).contains(&y)) // benchmarking
                || x >= 240)
        }
        IpAddr::V6(a) => {
            let s = a.segments()[0];
            !(a.is_loopback()
                || matches!(a.segments(), [0x2001, 0 | 0xdb8, ..]) // Teredo, documentation
                || a.is_unspecified()
                || a.is_multicast()
                || (s & 0xfe00) == 0xfc00 // unique local
                || (s & 0xffc0) == 0xfe80) // link-local
        }
    }
}

/// Whether `url` may be a destination: `https` (or `http` with `allow_private`), and a host
/// that is a name, or an address `addr_allowed`. A name is checked where it is resolved, at
/// each connection (`Guard`).
pub fn url_allowed(url: &str, allow_private: bool) -> Result<()> {
    let u = reqwest::Url::parse(url).context("otlp_http: a URL")?;
    match u.scheme() {
        "https" => {}
        "http" if allow_private => {}
        s => bail!("otlp_http: https only (not {s}), unless router.allow_private"),
    }
    ensure!(
        u.username().is_empty() && u.password().is_none(),
        "otlp_http: no credentials in the URL: a header"
    );
    // (an http(s) URL has a host: the URL parser refuses one without)
    let ip = match u.host() {
        Some(url::Host::Ipv4(a)) => IpAddr::V4(a),
        Some(url::Host::Ipv6(a)) => IpAddr::V6(a),
        _ => return Ok(()),
    };
    ensure!(
        addr_allowed(ip, allow_private),
        "otlp_http: {ip} is private, unless router.allow_private"
    );
    Ok(())
}

/// Whether every server of a comma separated list (`host:port`, with or without a scheme) may be
/// reached: each name is resolved now and every address it has must pass `addr_allowed`. For the
/// transports that do their own connecting (Kafka, NATS): an address a server later advertises
/// (Kafka metadata, NATS `connect_urls`) is not checked.
pub fn servers_allowed(list: &str, default_port: u16, allow_private: bool) -> Result<()> {
    use std::net::ToSocketAddrs;
    for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let hostport = entry.split_once("://").map_or(entry, |(_, rest)| rest);
        let hostport = hostport.split('/').next().unwrap_or_default();
        ensure!(
            !hostport.contains('@'),
            "{entry}: no credentials in a server address"
        );
        let has_port = hostport.rsplit_once(':').is_some_and(|(h, p)| {
            p.parse::<u16>().is_ok() && !(h.contains(':') && !h.ends_with(']'))
        });
        let target = match has_port {
            true => hostport.to_string(),
            false => format!("{hostport}:{default_port}"),
        };
        let found: Vec<SocketAddr> = target
            .to_socket_addrs()
            .with_context(|| format!("{entry}: cannot resolve"))?
            .collect();
        ensure!(!found.is_empty(), "{entry}: resolves to no address");
        if let Some(a) = found.iter().find(|a| !addr_allowed(a.ip(), allow_private)) {
            bail!("{entry}: {} is private, unless allow_private", a.ip());
        }
    }
    Ok(())
}

/// The resolver of destinations' names: only the addresses `addr_allowed` takes, so a name
/// that resolves (or later resolves again) to an internal address is not reached.
struct Guard {
    allow_private: bool,
}

impl reqwest::dns::Resolve for Guard {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow = self.allow_private;
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let ok: Vec<SocketAddr> = found.filter(|a| addr_allowed(a.ip(), allow)).collect();
            if ok.is_empty() {
                let why = format!("{} resolves to no public address", name.as_str());
                return Err(why.into());
            }
            Ok(Box::new(ok.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The HTTP client of a destination's sends: names resolved by `Guard`, no redirects (a
/// destination would choose where its spans go next), no proxy from the environment (it would
/// connect to a name `Guard` never resolved).
pub fn client(allow_private: bool) -> Result<reqwest::Client> {
    client_with(allow_private, None)
}

/// As `client`, with the destination's TLS: a client certificate (mTLS) and a CA to trust.
pub fn client_with(
    allow_private: bool,
    tls: Option<&crate::sink::TlsConfig>,
) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(Arc::new(Guard { allow_private }))
        .connect_timeout(Duration::from_secs(10));
    if let Some(t) = tls {
        let read = |what: &str, path: &str| {
            std::fs::read(path).with_context(|| format!("tls.{what}: cannot read {path}"))
        };
        if let (Some(cert), Some(key)) = (&t.client_cert, &t.client_key) {
            let mut pem = read("client_cert", cert)?;
            pem.push(b'\n');
            pem.extend(read("client_key", key)?);
            b = b.identity(
                reqwest::Identity::from_pem(&pem).context("tls: client_cert and client_key")?,
            );
        }
        if let Some(ca) = &t.ca {
            let certs = reqwest::Certificate::from_pem_bundle(&read("ca", ca)?)
                .with_context(|| format!("tls.ca: {ca} holds no certificate"))?;
            ensure!(!certs.is_empty(), "tls.ca: {ca} holds no certificate");
            for c in certs {
                b = b.add_root_certificate(c);
            }
        }
    }
    Ok(b.build()?)
}

/// The wait a `Retry-After` header asks for: seconds, or an HTTP-date (a date in the past is none).
pub fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = headers.get("retry-after")?.to_str().ok()?.trim();
    match v.parse::<u64>() {
        Ok(s) => Some(Duration::from_secs(s)),
        Err(_) => httpdate::parse_http_date(v)
            .ok()?
            .duration_since(std::time::SystemTime::now())
            .ok(),
    }
}

#[cfg(test)]
mod tests {
    /// Why: an allow-list by network must match exactly the addresses inside it, either family.
    #[test]
    fn cidrs_match_the_addresses_inside_them() {
        let c = |n: &str, ip: &str| cidr_contains(parse_cidr(n).unwrap(), ip.parse().unwrap());
        assert!(c("10.0.0.0/8", "10.200.1.2") && !c("10.0.0.0/8", "11.0.0.1"));
        assert!(c("192.168.1.7", "192.168.1.7") && !c("192.168.1.7", "192.168.1.8"));
        assert!(c("0.0.0.0/0", "8.8.8.8") && !c("0.0.0.0/0", "::1"));
        assert!(c("2001:db8::/32", "2001:db8:1::9") && !c("2001:db8::/32", "2001:db9::1"));
        assert!(
            c("10.0.0.0/8", "::ffff:10.1.1.1"),
            "a mapped address is its IPv4"
        );
        for bad in ["nope", "10.0.0.0/33", "::/129", "10.0.0.0/x", ""] {
            assert!(parse_cidr(bad).is_err(), "{bad}");
        }
    }

    use super::*;
    use proptest::prelude::*;

    fn private_v4(a: std::net::Ipv4Addr) -> bool {
        let n = u32::from(a);
        let nets: [(u32, u32); 14] = [
            (0x0000_0000, 8),
            (0x0a00_0000, 8),
            (0x6440_0000, 10),
            (0x7f00_0000, 8),
            (0xa9fe_0000, 16),
            (0xac10_0000, 12),
            (0xc000_0200, 24),
            (0xc0a8_0000, 16),
            (0xc612_0000, 15),
            (0xc633_6400, 24),
            (0xcb00_7100, 24),
            (0xe000_0000, 4),
            (0xf000_0000, 4),
            (0xffff_ffff, 32),
        ];
        nets.iter()
            .any(|&(net, len)| n >> (32 - len) == net >> (32 - len))
    }

    proptest! {
        /// Why (§3.5, SSRF): a tenant names its destination's URL; a name that resolves to
        /// the gateway's own network (a node, the cloud's metadata address) must not be
        /// reached, an IPv4 address mapped into IPv6 neither, and any address is reached when
        /// the operator allows it.
        #[test]
        fn a_destination_s_address_is_public_unless_the_operator_allows_any(a in any::<u32>(), b in any::<u128>()) {
            let v4 = std::net::Ipv4Addr::from(a);
            prop_assert_eq!(addr_allowed(IpAddr::V4(v4), false), !private_v4(v4));
            prop_assert_eq!(addr_allowed(IpAddr::V6(v4.to_ipv6_mapped()), false), !private_v4(v4));
            prop_assert!(addr_allowed(IpAddr::V4(v4), true));
            // (review of #979: the IPv6 forms that reach an IPv4 address, each the address's
            // answer: NAT64's well-known prefix, 6to4, IPv4-compatible)
            let [a0, a1, a2, a3] = v4.octets();
            let (hi, lo) = (u16::from_be_bytes([a0, a1]), u16::from_be_bytes([a2, a3]));
            for (form, v6) in [
                ("nat64", std::net::Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, hi, lo)),
                ("6to4", std::net::Ipv6Addr::new(0x2002, hi, lo, 0, 0, 0, 0, 1)),
                ("compatible", std::net::Ipv6Addr::new(0, 0, 0, 0, 0, 0, hi, lo)),
            ] {
                prop_assert_eq!(addr_allowed(IpAddr::V6(v6), false), !private_v4(v4), "{} {}", form, v6);
            }
            // (NAT64's local-use prefix: where it leads is the network's own)
            let local = std::net::Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, hi, lo);
            prop_assert!(!addr_allowed(IpAddr::V6(local), false));
            let v6 = std::net::Ipv6Addr::from(b);
            let embeds = v6.to_ipv4_mapped().is_some() || v6.segments()[..2] == [0x64, 0xff9b]
                || v6.segments()[0] == 0x2002 || v6.segments()[..6] == [0; 6];
            if !embeds {
                let s = v6.segments()[0];
                let private = v6.is_loopback() || v6.is_unspecified() || s >> 8 == 0xff
                    || s >> 9 == 0xfc >> 1 || s >> 6 == 0xfe80 >> 6;
                prop_assert_eq!(addr_allowed(IpAddr::V6(v6), false), !private);
            }
        }
    }

    /// Why: a destination's URL is https and public, with no credentials in it, unless the
    /// operator allows private ones.
    #[test]
    fn a_url_is_https_public_and_credential_free_unless_private_is_allowed() {
        for ok in ["https://api.example.com/v1/traces", "https://8.8.8.8/x"] {
            assert!(url_allowed(ok, false).is_ok(), "{ok}");
        }
        for bad in [
            "http://api.example.com",
            "https://u:p@api.example.com",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://169.254.169.254/latest",
            "ftp://x.example.com",
            "nonsense",
        ] {
            assert!(url_allowed(bad, false).is_err(), "{bad}");
        }
        assert!(url_allowed("http://127.0.0.1:4318/v1/traces", true).is_ok());
    }

    /// Why: IETF protocol assignments (192.0.0.0/24), Teredo (2001::/32) and the IPv6
    /// documentation range (2001:db8::/32) are not public destinations.
    #[test]
    fn special_purpose_ranges_are_not_public() {
        for bad in [
            "192.0.0.8",
            "192.0.0.170",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "2001:db8::1",
        ] {
            assert!(!addr_allowed(bad.parse().unwrap(), false), "{bad}");
        }
        assert!(addr_allowed("2001:4860:4860::8888".parse().unwrap(), false));
        assert!(addr_allowed("192.0.2.1".parse::<IpAddr>().unwrap(), true));
    }

    /// Why: a destination may say how long to wait in seconds or as a date; a bad or past one asks nothing.
    #[test]
    fn retry_after_is_seconds_or_an_http_date() {
        let h = |v: &str| {
            let mut m = reqwest::header::HeaderMap::new();
            m.insert("retry-after", v.parse().unwrap());
            retry_after(&m)
        };
        assert_eq!(h("7"), Some(Duration::from_secs(7)));
        assert_eq!(h(" 0 "), Some(Duration::ZERO));
        let soon = std::time::SystemTime::now() + Duration::from_secs(120);
        let d = h(&httpdate::fmt_http_date(soon)).unwrap();
        assert!(
            d > Duration::from_secs(100) && d <= Duration::from_secs(120),
            "{d:?}"
        );
        assert_eq!(h("Fri, 31 Dec 1999 23:59:59 GMT"), None);
        assert_eq!(h("soon"), None);
        assert_eq!(retry_after(&reqwest::header::HeaderMap::new()), None);
    }

    /// Why: a bad certificate path or file stops the router at its config, not at the first send.
    #[test]
    fn a_missing_or_bad_tls_file_is_an_error() {
        use crate::sink::TlsConfig;
        let t = |c: &str, k: &str, ca: &str| TlsConfig {
            client_cert: (!c.is_empty()).then(|| c.into()),
            client_key: (!k.is_empty()).then(|| k.into()),
            ca: (!ca.is_empty()).then(|| ca.into()),
        };
        assert!(client_with(false, Some(&t("/nope/c.pem", "/nope/k.pem", ""))).is_err());
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.pem");
        std::fs::write(&junk, "not a certificate").unwrap();
        let junk = junk.to_str().unwrap();
        assert!(client_with(false, Some(&t("", "", junk))).is_err());
        assert!(client_with(false, Some(&t(junk, junk, ""))).is_err());
        assert!(client_with(false, Some(&t("", "", ""))).is_ok());
    }

    /// Why: a name that resolves to an internal address is not connected to.
    #[tokio::test]
    async fn a_name_that_resolves_to_a_private_address_is_not_reached() {
        let c = client(false).unwrap();
        let e = c.get("https://localhost:1/").send().await.unwrap_err();
        assert!(format!("{e:?}").contains("no public address"), "{e:?}");
    }
}
