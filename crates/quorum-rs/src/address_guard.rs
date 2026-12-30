//! Keeps an address a person typed, that of their own provider for example,
//! from reaching the network this program runs in.
//!
//! 1. When the address is typed, [`Guard::vet`] answers the address to keep,
//!    or why it is refused.
//! 2. To call it, build one [`GuardedClient`] with [`Guard::client`] and start
//!    every request with [`GuardedClient::request`]. The rules hold again at
//!    each connection, on the very addresses connected to, so a name that
//!    has come to resolve elsewhere since is refused.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use quorum_rs::address_guard::{Guard, SystemResolver};
//! use std::{sync::Arc, time::Duration};
//!
//! let own_hosts = vec!["deployment.example".into()];
//! let guard = Guard { own_hosts, ..Guard::default() };
//! let kept = guard.vet("https://api.example.com/v1/", &SystemResolver).await?;
//!
//! let client = guard.client(Duration::from_secs(30), Arc::new(SystemResolver))?;
//! let models = format!("{}/models", kept.base_url);
//! let answer = client.request(reqwest::Method::GET, &models)?.send().await?;
//! # Ok(())
//! # }
//! ```

use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolving};
use reqwest::{Method, RequestBuilder, Url};

const MAX_TYPED_BYTES: usize = 300;

/// An address that lets a connection hang holds its caller no longer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Why an address is refused. It holds neither the address nor what it
/// resolved to, so it can be shown to whoever typed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// No `https` address with a host, too long, or one that carries a user,
    /// a password, a query or a fragment.
    #[error("the address is not a plain https address")]
    Shape,
    /// An address that is never connected to.
    #[error("the address is not allowed")]
    NotAllowed,
    /// A name that resolves to nothing now; a later try may succeed.
    #[error("the address does not resolve")]
    Unresolved,
}

impl Refused {
    /// The refusal behind an error of a request, when the guard is what
    /// stopped its connection.
    pub fn of(error: &reqwest::Error) -> Option<Self> {
        std::iter::successors(error.source(), |&cause| cause.source())
            .find_map(|cause| cause.downcast_ref().copied())
    }
}

/// Resolves a host name to its addresses.
#[async_trait::async_trait]
pub trait Resolve: Send + Sync {
    /// The addresses of `host`, each with `port`.
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>>;
}

/// The system's resolver.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemResolver;

#[async_trait::async_trait]
impl Resolve for SystemResolver {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok(tokio::net::lookup_host((host, port)).await?.collect())
    }
}

/// An address that passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vetted {
    /// The address to keep, normalized and without a trailing `/`.
    pub base_url: String,
    pub host: String,
    /// What the host resolved to when it was vetted.
    pub addrs: Vec<SocketAddr>,
}

/// The rules an address must pass, and what a deployment changes in them.
///
/// The scheme is `https`. The host is a name with a dot, outside
/// `localhost`, `.localhost`, `.internal`, `.local` and
/// [`own_hosts`](Self::own_hosts), whose every resolved address is public
/// ([`is_public`]), or is itself a public address. Any port is taken.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Guard {
    /// Takes `http` besides `https`, for a local stack.
    pub allow_http: bool,
    /// Takes loopback addresses, for a stand-in provider in a test.
    pub allow_loopback: bool,
    /// Host names, each with every name under it, and IP addresses that belong
    /// to the deployment and are refused.
    pub own_hosts: Vec<String>,
}

impl Guard {
    /// Vets an address as a person typed it.
    pub async fn vet(&self, typed: &str, resolver: &dyn Resolve) -> Result<Vetted, Refused> {
        let typed = typed.trim();
        if typed.len() > MAX_TYPED_BYTES {
            return Err(Refused::Shape);
        }
        let (url, host) = self.target(typed)?;
        if url.query().is_some() || url.fragment().is_some() {
            return Err(Refused::Shape);
        }
        let port = url.port_or_known_default().ok_or(Refused::Shape)?;
        Ok(Vetted {
            base_url: url.as_str().trim_end_matches('/').to_string(),
            addrs: self.addresses(&host, port, resolver).await?,
            host,
        })
    }

    /// An HTTP client that applies these rules at every connection. It
    /// follows no redirect, uses no proxy, the environment's included, since
    /// a proxy resolves names itself, and gives up after `timeout`.
    pub fn client(
        &self,
        timeout: Duration,
        resolver: Arc<dyn Resolve>,
    ) -> reqwest::Result<GuardedClient> {
        let guard = self.clone();
        let http = reqwest::Client::builder()
            .dns_resolver(Arc::new(AtConnection { guard, resolver }))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(timeout)
            .connect_timeout(timeout.min(CONNECT_TIMEOUT))
            .build()?;
        let guard = self.clone();
        Ok(GuardedClient { guard, http })
    }

    /// The URL and host of `raw`, once all that needs no resolving passed.
    fn target(&self, raw: &str) -> Result<(Url, String), Refused> {
        let url = Url::parse(raw).map_err(|_| Refused::Shape)?;
        let web = matches!(url.scheme(), "https" | "http");
        if !web || !url.username().is_empty() || url.password().is_some() {
            return Err(Refused::Shape);
        }
        if url.scheme() == "http" && !self.allow_http {
            return Err(Refused::NotAllowed);
        }
        let host = url.host_str().ok_or(Refused::Shape)?;
        let host = host.trim_matches(['[', ']']).to_string();
        self.check_host(&host)?;
        Ok((url, host))
    }

    /// The addresses of `host`, when each of them may be connected to.
    async fn addresses(
        &self,
        host: &str,
        port: u16,
        resolver: &dyn Resolve,
    ) -> Result<Vec<SocketAddr>, Refused> {
        if let Some(ip) = self.check_host(host)? {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        let found = resolver.resolve(host, port).await;
        let addrs = found.map_err(|_| Refused::Unresolved)?;
        if addrs.is_empty() {
            return Err(Refused::Unresolved);
        }
        addrs.iter().try_for_each(|a| self.check_ip(a.ip()))?;
        Ok(addrs)
    }

    /// Checks a host before it is resolved; answers the IP address it is.
    fn check_host(&self, host: &str) -> Result<Option<IpAddr>, Refused> {
        if let Ok(ip) = host.parse() {
            return self.check_ip(ip).map(|()| Some(ip));
        }
        let host = host.trim_end_matches('.');
        let under = |parent: &str| {
            host.strip_suffix(parent)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        };
        if !host.contains('.')
            || ["localhost", "internal", "local"].into_iter().any(under)
            || self.own_hosts.iter().any(|own| under(&normal(own)))
        {
            return Err(Refused::NotAllowed);
        }
        Ok(None)
    }

    fn check_ip(&self, ip: IpAddr) -> Result<(), Refused> {
        let own = |own: &String| normal(own).parse() == Ok(reached(ip));
        let allowed = is_public(ip) || (self.allow_loopback && ip.is_loopback());
        if allowed && !self.own_hosts.iter().any(own) {
            return Ok(());
        }
        tracing::warn!(%ip, "a typed address leads to an address that is not allowed");
        Err(Refused::NotAllowed)
    }
}

/// A host as a URL writes it: lowercase, an international name in its ASCII
/// form, without the dots around it.
fn normal(host: &str) -> String {
    let host = host.trim().trim_matches('.');
    let url = Url::parse(&format!("https://{host}")).ok();
    let written = url.as_ref().and_then(Url::host_str).unwrap_or(host);
    written.trim_matches(['[', ']']).to_ascii_lowercase()
}

/// An HTTP client whose every request and connection passes its [`Guard`].
#[derive(Debug, Clone)]
pub struct GuardedClient {
    guard: Guard,
    http: reqwest::Client,
}

impl GuardedClient {
    /// Starts a request to `url`, a vetted address with the path and query of
    /// the call. A redirect comes back as the answer.
    pub fn request(&self, method: Method, url: &str) -> Result<RequestBuilder, Refused> {
        // A URL that names an IP address is connected to without resolving.
        let (url, _) = self.guard.target(url)?;
        Ok(self.http.request(method, url))
    }
}

/// Resolves for the HTTP client, which connects to what this answers alone.
struct AtConnection {
    guard: Guard,
    resolver: Arc<dyn Resolve>,
}

impl reqwest::dns::Resolve for AtConnection {
    fn resolve(&self, name: Name) -> Resolving {
        let (guard, resolver) = (self.guard.clone(), self.resolver.clone());
        Box::pin(async move {
            // Port 0 stands for the port of the URL.
            let addrs = guard.addresses(name.as_str(), 0, &*resolver).await?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Whether `ip` is an address of the public internet. Private, loopback,
/// link-local, carrier-grade NAT, multicast, documentation, benchmarking and
/// reserved ranges and the cloud metadata addresses are not, nor is an IPv6
/// address that carries such an IPv4 one (mapped, compatible, NAT64, 6to4).
pub fn is_public(ip: IpAddr) -> bool {
    match reached(ip) {
        IpAddr::V4(ip) => {
            !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_documentation())
                && !matches!(
                    ip.octets(),
                    [0 | 224.., ..]
                        | [100, 64..=127, ..]
                        | [168, 63, 129, 16] // a cloud's metadata address in public space
                        | [192, 0, 0, _]
                        | [192, 88, 99, _]
                        | [198, 18..=19, ..]
                )
        }
        // 2000::/3 without 2001::/23, Teredo and benchmarking among it, and
        // the documentation ranges.
        IpAddr::V6(ip) => match ip.segments() {
            [0x2001, 0..0x200 | 0x0db8, ..] | [0x3fff, 0..0x1000, ..] => false,
            [first, ..] => first & 0xe000 == 0x2000,
        },
    }
}

/// The IPv4 address an IPv6 address carries, or `ip` itself.
fn reached(ip: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = ip else { return ip };
    let (high, low) = match v6.segments() {
        [0, 0, 0, 0, 0, 0 | 0xffff, high, low] => (high, low),
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => (high, low),
        [0x2002, high, low, ..] => (high, low),
        _ => return ip,
    };
    Ipv4Addr::from(u32::from(high) << 16 | u32::from(low)).into()
}
