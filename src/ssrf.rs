//! Network destination policy (SSRF protection).
//!
//! Three layers work together so that the scraper can only ever talk to
//! public hosts unless the operator explicitly opts in:
//!
//! 1. [`NetPolicy::check_url`] validates a URL before any request is issued:
//!    scheme, embedded credentials, blocked ports, local/internal host names and
//!    IP literals. It runs for seeds, discovered links, pagination links, every
//!    redirect hop and robots.txt requests.
//! 2. [`GuardedResolver`] is installed as reqwest's DNS resolver, so every
//!    hostname the HTTP client connects to is resolved *and validated in the same
//!    step that produces the socket addresses used for the connection*. There is
//!    no window between "check" and "connect" for DNS rebinding to exploit.
//! 3. The fetcher re-checks the peer address of every response it receives.
//!
//! When a proxy is configured, name resolution for targets happens on the proxy.
//! The fetcher then performs a best-effort pre-resolution check
//! ([`NetPolicy::precheck_resolved`]) but the proxy's own egress policy is the
//! authoritative control.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use ipnet::IpNet;
use url::{Host, Url};

/// Ports that browsers refuse to connect to (WHATWG Fetch "bad port" list).
/// Talking HTTP to these services enables cross-protocol attacks (SMTP, IRC, ...).
const BLOCKED_PORTS: &[u16] = &[
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
    102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427,
    465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990,
    993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667,
    6668, 6669, 6679, 6697, 10080,
];

/// Host-name suffixes that can only resolve inside private networks
/// (RFC 6761/6762/8375, ICANN's private-use `.internal`, never-delegated TLDs).
const LOCAL_SUFFIXES: &[&str] = &[
    "localhost",
    "local",
    "internal",
    "localdomain",
    "home.arpa",
    "lan",
    "intranet",
    "corp",
    "home",
];

/// Well-known cloud instance-metadata / platform endpoints. These stay blocked
/// even with `allow_private_networks`; only an explicit `allowed_ips` entry
/// can open them.
const METADATA_V4: &[Ipv4Addr] = &[
    Ipv4Addr::new(169, 254, 169, 254), // AWS, GCP, Azure, OpenStack, DigitalOcean, ...
    Ipv4Addr::new(169, 254, 170, 2),   // AWS ECS task metadata
    Ipv4Addr::new(169, 254, 170, 23),  // AWS EKS Pod Identity agent
    Ipv4Addr::new(100, 100, 100, 200), // Alibaba Cloud
    Ipv4Addr::new(192, 0, 0, 192),     // Oracle Cloud (legacy)
    Ipv4Addr::new(168, 63, 129, 16),   // Azure WireServer / platform endpoint
];
const METADATA_V6: &[Ipv6Addr] = &[
    Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254), // AWS IMDS (IPv6)
    Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0023), // AWS EKS Pod Identity (IPv6)
];

/// Classification of an IP address by routability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressClass {
    Public,
    Unspecified,
    Loopback,
    /// RFC 1918, IPv6 unique-local and deprecated site-local ranges.
    Private,
    /// RFC 6598 shared address space (carrier-grade NAT).
    SharedCgnat,
    LinkLocal,
    CloudMetadata,
    Multicast,
    Broadcast,
    Documentation,
    Benchmarking,
    Reserved,
    /// Teredo / 6to4 tunnels, which can smuggle traffic to arbitrary IPv4 hosts.
    Tunnel,
}

impl AddressClass {
    /// Ranges that `allow_private_networks` opens (intranet crawling).
    fn is_private_network(self) -> bool {
        matches!(
            self,
            Self::Loopback | Self::Private | Self::SharedCgnat | Self::LinkLocal
        )
    }
}

impl fmt::Display for AddressClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Public => "public",
            Self::Unspecified => "unspecified",
            Self::Loopback => "loopback",
            Self::Private => "private-network",
            Self::SharedCgnat => "carrier-grade-NAT",
            Self::LinkLocal => "link-local",
            Self::CloudMetadata => "cloud-metadata",
            Self::Multicast => "multicast",
            Self::Broadcast => "broadcast",
            Self::Documentation => "documentation",
            Self::Benchmarking => "benchmarking",
            Self::Reserved => "reserved",
            Self::Tunnel => "tunnel (Teredo/6to4)",
        })
    }
}

/// Why a destination was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Blocked {
    #[error("unsupported URL scheme `{0}` (only http and https are allowed)")]
    Scheme(String),
    #[error("URL has no host")]
    MissingHost,
    #[error("URLs with embedded credentials are not allowed")]
    Credentials,
    #[error("port {0} is on the blocked-port list")]
    Port(u16),
    #[error("host `{0}` is a local or internal name")]
    LocalName(String),
    #[error("{ip} is a {class} address")]
    Address { ip: IpAddr, class: AddressClass },
    #[error("host `{host}` resolves to {ip}, a {class} address")]
    Resolved {
        host: String,
        ip: IpAddr,
        class: AddressClass,
    },
}

/// Classifies an IP address. IPv4-mapped IPv6 addresses are classified by their
/// embedded IPv4 address.
pub fn classify_ip(ip: IpAddr) -> AddressClass {
    match ip {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => classify_v6(v6),
    }
}

fn classify_v4(ip: Ipv4Addr) -> AddressClass {
    use AddressClass::*;
    if METADATA_V4.contains(&ip) {
        return CloudMetadata;
    }
    match ip.octets() {
        [0, 0, 0, 0] => Unspecified,
        [0, ..] => Reserved,
        [10, ..] => Private,
        [100, b, ..] if (64..=127).contains(&b) => SharedCgnat,
        [127, ..] => Loopback,
        [169, 254, ..] => LinkLocal,
        [172, b, ..] if (16..=31).contains(&b) => Private,
        [192, 0, 0, _] => Reserved,
        [192, 0, 2, _] | [198, 51, 100, _] | [203, 0, 113, _] => Documentation,
        [192, 88, 99, _] => Reserved,
        [192, 168, ..] => Private,
        [198, 18 | 19, ..] => Benchmarking,
        [255, 255, 255, 255] => Broadcast,
        [a, ..] if (224..=239).contains(&a) => Multicast,
        [a, ..] if a >= 240 => Reserved,
        _ => Public,
    }
}

fn classify_v6(ip: Ipv6Addr) -> AddressClass {
    use AddressClass::*;
    if let Some(v4) = ip.to_ipv4_mapped() {
        return classify_v4(v4);
    }
    if METADATA_V6.contains(&ip) {
        return CloudMetadata;
    }
    if ip.is_unspecified() {
        return Unspecified;
    }
    if ip.is_loopback() {
        return Loopback;
    }
    let s = ip.segments();
    let embedded_v4 =
        || Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
    match s {
        // Deprecated IPv4-compatible addresses (::a.b.c.d).
        [0, 0, 0, 0, 0, 0, _, _] => Reserved,
        // NAT64 well-known prefix 64:ff9b::/96: judge by the embedded IPv4 target.
        [0x64, 0xff9b, 0, 0, 0, 0, _, _] => classify_v4(embedded_v4()),
        // Local-use NAT64 64:ff9b:1::/48.
        [0x64, 0xff9b, 1, ..] => Private,
        // Discard-only 100::/64.
        [0x100, 0, 0, 0, ..] => Reserved,
        // Teredo 2001::/32.
        [0x2001, 0, ..] => Tunnel,
        // Benchmarking 2001:2::/48.
        [0x2001, 2, 0, ..] => Benchmarking,
        // Documentation 2001:db8::/32.
        [0x2001, 0xdb8, ..] => Documentation,
        // Remaining IETF protocol assignments 2001::/23.
        [0x2001, b, ..] if b < 0x200 => Reserved,
        // 6to4 2002::/16.
        [0x2002, ..] => Tunnel,
        // Documentation 3fff::/20.
        [0x3fff, b, ..] if b < 0x1000 => Documentation,
        [a, ..] if a & 0xfe00 == 0xfc00 => Private, // unique local fc00::/7
        [a, ..] if a & 0xffc0 == 0xfe80 => LinkLocal, // fe80::/10
        [a, ..] if a & 0xffc0 == 0xfec0 => Private, // deprecated site-local fec0::/10
        [a, ..] if a & 0xff00 == 0xff00 => Multicast,
        // Only 2000::/3 is allocated for global unicast.
        [a, ..] if a & 0xe000 != 0x2000 => Reserved,
        _ => Public,
    }
}

/// Which destinations the scraper may connect to.
#[derive(Debug, Clone, Default)]
pub struct NetPolicy {
    allow_private_networks: bool,
    allowed_nets: Vec<IpNet>,
}

impl NetPolicy {
    /// `allow_private_networks` opens loopback, RFC 1918, CGNAT, link-local and
    /// unique-local ranges (and local host names). `allowed_nets` are explicit
    /// exceptions that override every rule, including cloud-metadata blocking.
    pub fn new(allow_private_networks: bool, allowed_nets: Vec<IpNet>) -> Self {
        Self {
            allow_private_networks,
            allowed_nets,
        }
    }

    /// The default policy: public destinations only.
    pub fn strict() -> Self {
        Self::default()
    }

    pub fn allows_private_networks(&self) -> bool {
        self.allow_private_networks
    }

    /// Validates a URL before a request is made.
    pub fn check_url(&self, url: &Url) -> Result<(), Blocked> {
        match url.scheme() {
            "http" | "https" => {}
            other => return Err(Blocked::Scheme(other.to_owned())),
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Blocked::Credentials);
        }
        if let Some(port) = url.port()
            && BLOCKED_PORTS.contains(&port)
        {
            return Err(Blocked::Port(port));
        }
        match url.host() {
            None => Err(Blocked::MissingHost),
            Some(Host::Ipv4(ip)) => self.check_ip(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => self.check_ip(IpAddr::V6(ip)),
            Some(Host::Domain(domain)) => self.check_domain(domain),
        }
    }

    /// Validates a concrete IP address (literal hosts, DNS answers, peer addresses).
    pub fn check_ip(&self, ip: IpAddr) -> Result<(), Blocked> {
        let ip = ip.to_canonical();
        if self.allowed_nets.iter().any(|net| net.contains(&ip)) {
            return Ok(());
        }
        match classify_ip(ip) {
            AddressClass::Public => Ok(()),
            class if class.is_private_network() && self.allow_private_networks => Ok(()),
            class => Err(Blocked::Address { ip, class }),
        }
    }

    fn check_domain(&self, domain: &str) -> Result<(), Blocked> {
        if self.allow_private_networks {
            return Ok(());
        }
        let name = domain.trim_end_matches('.').to_ascii_lowercase();
        // Single-label names ("intranet", "metadata", "router") are resolved through
        // DNS search domains, i.e. inside the local network.
        let local = !name.contains('.')
            || LOCAL_SUFFIXES.iter().any(|suffix| {
                name == *suffix
                    || (name.len() > suffix.len()
                        && name.ends_with(suffix)
                        && name.as_bytes()[name.len() - suffix.len() - 1] == b'.')
            });
        if local {
            Err(Blocked::LocalName(name))
        } else {
            Ok(())
        }
    }

    /// Resolves `host` and validates every returned address.
    pub async fn resolve_checked(&self, host: &str) -> Result<Vec<SocketAddr>, ResolveError> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, 0))
            .await
            .map_err(ResolveError::Lookup)?
            .collect();
        if addrs.is_empty() {
            return Err(ResolveError::Lookup(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no addresses found for `{host}`"),
            )));
        }
        self.check_resolved(host, &addrs)?;
        Ok(addrs)
    }

    fn check_resolved(&self, host: &str, addrs: &[SocketAddr]) -> Result<(), Blocked> {
        // Reject the host if *any* answer is disallowed: a name that mixes public and
        // private answers is a rebinding attempt or a misconfiguration.
        for addr in addrs {
            if let Err(Blocked::Address { ip, class }) = self.check_ip(addr.ip()) {
                return Err(Blocked::Resolved {
                    host: host.to_owned(),
                    ip,
                    class,
                });
            }
        }
        Ok(())
    }

    /// Best-effort validation for proxied requests, where the proxy (not us)
    /// resolves the target. Resolution failures are ignored because the proxy may
    /// be able to resolve names that the local resolver cannot.
    pub async fn precheck_resolved(&self, url: &Url) -> Result<(), Blocked> {
        let Some(Host::Domain(domain)) = url.host() else {
            return Ok(()); // IP literals were already validated by `check_url`.
        };
        match self.resolve_checked(domain).await {
            Err(ResolveError::Blocked(blocked)) => Err(blocked),
            _ => Ok(()),
        }
    }
}

/// Failure of [`NetPolicy::resolve_checked`].
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("DNS lookup failed: {0}")]
    Lookup(#[source] io::Error),
    #[error(transparent)]
    Blocked(#[from] Blocked),
}

/// reqwest DNS resolver that refuses to hand out disallowed addresses.
#[derive(Debug, Clone)]
pub struct GuardedResolver {
    policy: Arc<NetPolicy>,
    /// Proxy host names: operator-configured infrastructure that may live on a
    /// private network.
    exempt_hosts: Arc<HashSet<String>>,
}

impl GuardedResolver {
    pub fn new(policy: Arc<NetPolicy>, exempt_hosts: impl IntoIterator<Item = String>) -> Self {
        let exempt_hosts = exempt_hosts
            .into_iter()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            .collect();
        Self {
            policy,
            exempt_hosts: Arc::new(exempt_hosts),
        }
    }
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
        let policy = Arc::clone(&self.policy);
        let exempt = self.exempt_hosts.contains(&host);
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if !exempt {
                policy.check_resolved(&host, &addrs)?;
            }
            let addrs: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(addrs)
        })
    }
}

/// Finds a [`Blocked`] error anywhere in an error's source chain (e.g. inside a
/// `reqwest::Error` produced by [`GuardedResolver`]).
pub fn find_blocked<'a>(mut err: &'a (dyn std::error::Error + 'static)) -> Option<&'a Blocked> {
    loop {
        if let Some(blocked) = err.downcast_ref::<Blocked>() {
            return Some(blocked);
        }
        err = err.source()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::Resolve;
    use std::str::FromStr;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn classifies_ipv4_ranges() {
        use AddressClass::*;
        let cases = [
            ("8.8.8.8", Public),
            ("93.184.216.34", Public),
            ("0.0.0.0", Unspecified),
            ("0.1.2.3", Reserved),
            ("10.1.2.3", Private),
            ("100.64.0.1", SharedCgnat),
            ("100.128.0.1", Public),
            ("127.0.0.1", Loopback),
            ("127.255.255.254", Loopback),
            ("169.254.1.1", LinkLocal),
            ("169.254.169.254", CloudMetadata),
            ("100.100.100.200", CloudMetadata),
            ("168.63.129.16", CloudMetadata),
            ("172.16.0.1", Private),
            ("172.31.255.255", Private),
            ("172.32.0.1", Public),
            ("192.0.0.8", Reserved),
            ("192.0.0.192", CloudMetadata),
            ("192.0.2.1", Documentation),
            ("192.168.1.1", Private),
            ("198.18.0.1", Benchmarking),
            ("198.51.100.7", Documentation),
            ("203.0.113.9", Documentation),
            ("224.0.0.1", Multicast),
            ("240.0.0.1", Reserved),
            ("255.255.255.255", Broadcast),
        ];
        for (addr, expected) in cases {
            assert_eq!(classify_ip(ip(addr)), expected, "{addr}");
        }
    }

    #[test]
    fn classifies_ipv6_ranges() {
        use AddressClass::*;
        let cases = [
            ("2606:4700:4700::1111", Public),
            ("::", Unspecified),
            ("::1", Loopback),
            ("::ffff:127.0.0.1", Loopback),
            ("::ffff:10.0.0.1", Private),
            ("::ffff:8.8.8.8", Public),
            ("::127.0.0.1", Reserved),
            ("64:ff9b::a00:1", Private),  // NAT64 -> 10.0.0.1
            ("64:ff9b::808:808", Public), // NAT64 -> 8.8.8.8
            ("64:ff9b:1::1", Private),
            ("100::1", Reserved),
            ("2001::1", Tunnel),
            ("2001:db8::1", Documentation),
            ("2002:7f00:1::1", Tunnel),
            ("3fff::1", Documentation),
            ("fc00::1", Private),
            ("fd12:3456::1", Private),
            ("fd00:ec2::254", CloudMetadata),
            ("fe80::1", LinkLocal),
            ("fec0::1", Private),
            ("ff02::1", Multicast),
            ("4000::1", Reserved),
        ];
        for (addr, expected) in cases {
            assert_eq!(classify_ip(ip(addr)), expected, "{addr}");
        }
    }

    #[test]
    fn strict_policy_blocks_internal_urls() {
        let policy = NetPolicy::strict();
        let blocked = [
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1:8080/",
            "http://2130706433/",      // decimal form of 127.0.0.1
            "http://0x7f.0.0.1/",      // hex form of 127.0.0.1
            "http://[::ffff:7f00:1]/", // IPv4-mapped loopback
            "http://localhost/",
            "http://foo.localhost/",
            "http://metadata.google.internal/",
            "http://printer.local/",
            "http://router/",
            "http://example.com:25/",
            "http://user:pass@example.com/",
            "ftp://example.com/",
            "file:///etc/passwd",
        ];
        for u in blocked {
            assert!(policy.check_url(&url(u)).is_err(), "{u} should be blocked");
        }
        for u in [
            "https://example.com/",
            "http://example.com:8080/path?q=1",
            "https://93.184.216.34/",
            "https://sub.domain.example.org./",
        ] {
            assert!(policy.check_url(&url(u)).is_ok(), "{u} should be allowed");
        }
    }

    #[test]
    fn local_name_checks_ignore_case_and_a_trailing_dot() {
        let policy = NetPolicy::strict();
        for u in [
            "http://LOCALHOST/",
            "http://localhost./",
            "http://Foo.LOCALHOST./",
            "http://Printer.LOCAL/",
            "http://METADATA.GOOGLE.INTERNAL./",
        ] {
            assert!(policy.check_url(&url(u)).is_err(), "{u} should be blocked");
        }
        assert!(policy.check_url(&url("https://Example.COM./")).is_ok());
        // An allowlist entry opens an IP literal but not a local host name.
        let policy = NetPolicy::new(false, vec!["127.0.0.1/32".parse().unwrap()]);
        assert!(policy.check_url(&url("http://localhost./")).is_err());
    }

    #[test]
    fn reports_specific_reasons() {
        let policy = NetPolicy::strict();
        assert_eq!(
            policy.check_url(&url("http://169.254.169.254/")),
            Err(Blocked::Address {
                ip: ip("169.254.169.254"),
                class: AddressClass::CloudMetadata
            })
        );
        assert_eq!(
            policy.check_url(&url("gopher://example.com/")),
            Err(Blocked::Scheme("gopher".into()))
        );
        assert_eq!(
            policy.check_url(&url("http://example.com:6667/")),
            Err(Blocked::Port(6667))
        );
    }

    #[test]
    fn allow_private_networks_still_blocks_metadata() {
        let policy = NetPolicy::new(true, vec![]);
        assert!(policy.check_url(&url("http://127.0.0.1:3000/")).is_ok());
        assert!(policy.check_url(&url("http://192.168.1.10/")).is_ok());
        assert!(policy.check_url(&url("http://intranet/")).is_ok());
        assert!(policy.check_url(&url("http://169.254.169.254/")).is_err());
        assert!(policy.check_url(&url("http://0.0.0.0/")).is_err());
        assert!(policy.check_url(&url("http://224.0.0.1/")).is_err());
    }

    #[test]
    fn explicit_allowlist_overrides_everything_but_names() {
        let policy = NetPolicy::new(false, vec!["127.0.0.1/32".parse().unwrap()]);
        assert!(policy.check_url(&url("http://127.0.0.1:4000/")).is_ok());
        assert!(policy.check_ip(ip("::ffff:127.0.0.1")).is_ok());
        assert!(policy.check_url(&url("http://127.0.0.2/")).is_err());
        assert!(policy.check_url(&url("http://localhost:4000/")).is_err());
        let metadata = NetPolicy::new(false, vec!["169.254.169.254/32".parse().unwrap()]);
        assert!(metadata.check_url(&url("http://169.254.169.254/")).is_ok());
    }

    #[tokio::test]
    async fn resolver_rejects_names_that_resolve_to_loopback() {
        // `localhost` resolves via the hosts file, so this needs no network access.
        let resolver = GuardedResolver::new(Arc::new(NetPolicy::strict()), Vec::<String>::new());
        let err = match resolver
            .resolve(reqwest::dns::Name::from_str("localhost").unwrap())
            .await
        {
            Ok(_) => panic!("localhost must not resolve under the strict policy"),
            Err(err) => err,
        };
        let blocked = find_blocked(err.as_ref()).expect("error should carry Blocked");
        assert!(matches!(
            blocked,
            Blocked::Resolved {
                class: AddressClass::Loopback,
                ..
            }
        ));

        let exempt = GuardedResolver::new(Arc::new(NetPolicy::strict()), vec!["localhost".into()]);
        assert!(
            exempt
                .resolve(reqwest::dns::Name::from_str("localhost").unwrap())
                .await
                .is_ok()
        );
    }
}
