//! What `address_guard::Guard::vet` takes and refuses, on resolvers the tests
//! control.

use std::net::{IpAddr, SocketAddr};

use quorum_rs::address_guard::{Guard, Refused, Resolve, Vetted, is_public};

/// A resolver of fixed names; any other name resolves to nothing.
struct Names(Vec<(&'static str, &'static str)>);

#[async_trait::async_trait]
impl Resolve for Names {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let found: Vec<SocketAddr> = self
            .0
            .iter()
            .filter(|(name, _)| *name == host)
            .map(|(_, ip)| SocketAddr::new(ip.parse().unwrap(), port))
            .collect();
        if found.is_empty() {
            return Err(std::io::Error::other("unknown name"));
        }
        Ok(found)
    }
}

fn names() -> Names {
    Names(vec![
        ("api.example.com", "93.184.215.14"),
        ("api.example.com", "2606:2800:21f:cb07:6820:80da:af6b:8b2c"),
        ("private.example.com", "10.1.2.3"),
        ("mixed.example.com", "93.184.215.14"),
        ("mixed.example.com", "192.168.1.1"),
        ("metadata.example.com", "169.254.169.254"),
        ("mapped.example.com", "::ffff:127.0.0.1"),
        ("cgnat.example.com", "100.64.0.1"),
        ("ula.example.com", "fd00::1"),
        ("own-address.example.com", "93.184.215.99"),
        ("xn--bcher-kva.example.com", "93.184.215.14"),
    ])
}

fn guard() -> Guard {
    Guard {
        own_hosts: vec![
            "deployment.example.org".into(),
            "Orchestrator.Example.org.".into(),
            "bücher.example.org".into(),
            "93.184.215.99".into(),
            String::new(),
        ],
        ..Guard::default()
    }
}

async fn vet(url: &str) -> Result<Vetted, Refused> {
    guard().vet(url, &names()).await
}

/// One address of every class the rules refuse.
const NOT_PUBLIC: &[&str] = &[
    "0.1.2.3",            // this network
    "0.0.0.0",            // unspecified
    "127.0.0.1",          // loopback
    "10.1.2.3",           // private
    "172.16.5.4",         // private
    "172.31.255.255",     // private
    "192.168.1.1",        // private
    "169.254.169.254",    // link-local, a metadata address
    "100.64.0.1",         // carrier-grade NAT
    "100.100.100.200",    // carrier-grade NAT, a metadata address
    "100.127.255.254",    // carrier-grade NAT
    "168.63.129.16",      // a metadata address in public space
    "192.0.0.8",          // IETF 192.0.0.0/24
    "192.88.99.1",        // 6to4 relays
    "198.18.0.1",         // benchmarking
    "198.19.255.1",       // benchmarking
    "192.0.2.1",          // documentation
    "198.51.100.1",       // documentation
    "203.0.113.1",        // documentation
    "224.0.0.1",          // multicast
    "240.0.0.1",          // reserved
    "255.255.255.255",    // broadcast
    "::",                 // unspecified
    "::1",                // loopback
    "fd00::1",            // unique-local
    "fd00:ec2::254",      // unique-local, a metadata address
    "fc00::1",            // unique-local
    "fe80::1",            // link-local
    "fec0::1",            // site-local
    "ff02::1",            // multicast
    "100::1",             // discard-only
    "2001:db8::1",        // documentation
    "3fff::1",            // documentation
    "2001:2::1",          // benchmarking
    "2001:0:a00:1::1",    // Teredo
    "64:ff9b:1::a00:1",   // local NAT64
    "::ffff:10.0.0.1",    // IPv4-mapped private
    "::ffff:127.0.0.1",   // IPv4-mapped loopback
    "::ffff:0:127.0.0.1", // IPv4-translated loopback
    "::10.0.0.1",         // IPv4-compatible private
    "64:ff9b::a00:1",     // NAT64 private
    "64:ff9b::a9fe:a9fe", // NAT64 of a metadata address
    "2002:7f00:1::",      // 6to4 of loopback
    "2002:0a00:0001::1",  // 6to4 of private
];

#[test]
fn public_addresses_are_told_from_every_other_range() {
    for public in [
        "93.184.215.14",
        "8.8.8.8",
        "100.128.0.1",
        "172.32.0.1",
        "2606:4700::1111",
        "2001:4860:4860::8888",
        "2002:5db8:d70e::1",
        "::ffff:8.8.8.8",
        "64:ff9b::808:808",
    ] {
        assert!(is_public(public.parse().unwrap()), "{public} is public");
    }
    for ip in NOT_PUBLIC {
        assert!(!is_public(ip.parse().unwrap()), "{ip} is not public");
    }
}

#[tokio::test]
async fn an_address_not_public_is_refused_as_typed_and_as_resolved() {
    for ip in NOT_PUBLIC {
        let typed = match ip.parse().unwrap() {
            IpAddr::V4(ip) => format!("https://{ip}/v1"),
            IpAddr::V6(ip) => format!("https://[{ip}]:8443/v1"),
        };
        assert_eq!(vet(&typed).await, Err(Refused::NotAllowed), "{typed}");
        for resolver in [
            Names(vec![("api.example.com", ip)]),
            Names(vec![
                ("api.example.com", "93.184.216.34"),
                ("api.example.com", ip),
            ]),
        ] {
            assert_eq!(
                guard().vet("https://api.example.com/v1", &resolver).await,
                Err(Refused::NotAllowed),
                "resolved to {ip}"
            );
        }
    }
}

#[tokio::test]
async fn a_public_https_address_passes_with_its_path_and_resolved_addresses() {
    let vetted = vet("https://API.example.com:8443/v1/").await.unwrap();
    assert_eq!(vetted.base_url, "https://api.example.com:8443/v1");
    assert_eq!(vetted.host, "api.example.com");
    assert_eq!(vetted.addrs.len(), 2);
    assert!(vetted.addrs.iter().all(|a| a.port() == 8443));
    let plain = vet("https://api.example.com").await.unwrap();
    assert_eq!(plain.base_url, "https://api.example.com");
    assert!(plain.addrs.iter().all(|a| a.port() == 443));
    let literal = vet("https://93.184.216.34/v1").await.unwrap();
    assert_eq!(literal.addrs, ["93.184.216.34:443".parse().unwrap()]);
    let international = vet("https://BÜCHER.example.com/v1").await.unwrap();
    assert_eq!(international.host, "xn--bcher-kva.example.com");
}

#[tokio::test]
async fn every_refused_class_is_refused() {
    let with_password = format!("https://{}@api.example.com/v1", ["user", "pass"].join(":"));
    let long = format!("https://api.example.com/{}", "a".repeat(300));
    let cases = [
        ("http://api.example.com/v1", Refused::NotAllowed),
        (with_password.as_str(), Refused::Shape),
        ("https://user@api.example.com/v1", Refused::Shape),
        ("https://api.example.com/v1?key=x", Refused::Shape),
        ("https://api.example.com/v1#x", Refused::Shape),
        ("ftp://api.example.com/v1", Refused::Shape),
        ("file:///etc/passwd", Refused::Shape),
        ("not a url", Refused::Shape),
        ("", Refused::Shape),
        (long.as_str(), Refused::Shape),
        ("https://localhost/v1", Refused::NotAllowed),
        ("https://LOCALHOST./v1", Refused::NotAllowed),
        ("https://api.localhost/v1", Refused::NotAllowed),
        ("https://orchestrator/v1", Refused::NotAllowed),
        ("https://kms.internal/v1", Refused::NotAllowed),
        ("https://kms.internal./v1", Refused::NotAllowed),
        ("https://printer.local/v1", Refused::NotAllowed),
        ("https://deployment.example.org/v1", Refused::NotAllowed),
        ("https://api.deployment.example.org/v1", Refused::NotAllowed),
        (
            "https://api.orchestrator.example.org./v1",
            Refused::NotAllowed,
        ),
        ("https://api.BÜCHER.example.org/v1", Refused::NotAllowed),
        ("https://93.184.215.99/v1", Refused::NotAllowed),
        ("https://[::ffff:93.184.215.99]/v1", Refused::NotAllowed),
        ("https://own-address.example.com/v1", Refused::NotAllowed),
        ("https://private.example.com/v1", Refused::NotAllowed),
        ("https://mixed.example.com/v1", Refused::NotAllowed),
        ("https://metadata.example.com/v1", Refused::NotAllowed),
        ("https://mapped.example.com/v1", Refused::NotAllowed),
        ("https://cgnat.example.com/v1", Refused::NotAllowed),
        ("https://ula.example.com/v1", Refused::NotAllowed),
        ("https://nowhere.example.com/v1", Refused::Unresolved),
        ("https://notdeployment.example.org/v1", Refused::Unresolved),
    ];
    for (url, refusal) in cases {
        assert_eq!(vet(url).await, Err(refusal), "{url}");
    }
    assert_eq!(
        guard().vet("https://api.example.com", &Empty).await,
        Err(Refused::Unresolved),
        "a name without an address"
    );
}

/// Answers every name with no address.
struct Empty;

#[async_trait::async_trait]
impl Resolve for Empty {
    async fn resolve(&self, _: &str, _: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn an_odd_spelling_of_an_address_is_read_as_the_address() {
    for host in [
        "2130706433",
        "0x7f000001",
        "017700000001",
        "0177.0.0.1",
        "0x7f.1",
        "127.1",
        "127.0.0.1.",
        "%31%32%37.0.0.1",
        "①②⑦.0.0.1",
        "127。0。0。1",
    ] {
        let url = format!("https://{host}/v1");
        assert_eq!(vet(&url).await, Err(Refused::NotAllowed), "{url}");
    }
}

#[tokio::test]
async fn http_and_loopback_pass_only_where_the_caller_allows_them() {
    let open = Guard {
        allow_http: true,
        ..guard()
    };
    assert!(
        open.vet("http://api.example.com/v1", &names())
            .await
            .is_ok()
    );
    assert_eq!(
        open.vet("http://127.0.0.1:8080/v1", &names()).await,
        Err(Refused::NotAllowed),
        "http opens no loopback"
    );
    let local = Guard {
        allow_loopback: true,
        ..open
    };
    assert!(
        local
            .vet("http://127.0.0.1:8080/v1", &names())
            .await
            .is_ok()
    );
    for url in [
        "http://metadata.example.com/",
        "http://10.0.0.1/v1",
        "http://provider:8080/v1",
    ] {
        assert_eq!(
            local.vet(url, &names()).await,
            Err(Refused::NotAllowed),
            "loopback opens no other network: {url}"
        );
    }
}

#[tokio::test]
async fn a_refusal_says_neither_the_address_nor_what_it_resolved_to() {
    for url in [
        "https://private.example.com/v1",
        "https://nowhere.example.com/v1",
        "https://api.example.com/v1?key=sk-typed",
    ] {
        let refused = vet(url).await.unwrap_err();
        let shown = format!("{refused} {refused:?}");
        for hidden in ["example.com", "10.1.2.3", "sk-typed"] {
            assert!(!shown.contains(hidden), "{shown}");
        }
    }
}
