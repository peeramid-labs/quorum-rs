//! `address_guard::GuardedClient` holds the rules at every connection:
//! against a name that resolves elsewhere later, a redirect and a proxy.

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use quorum_rs::address_guard::{Guard, GuardedClient, Refused, Resolve};
use reqwest::Method;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

const PUBLIC: &str = "93.184.215.14";
const LOOPBACK: &str = "127.0.0.1";
const PROXY_CHILD: &str = "ADDRESS_GUARD_PROXY_CHILD";

/// Answers every name with the next address of a list, then with its last.
struct Rebinding {
    answers: Vec<&'static str>,
    asked: AtomicUsize,
}

fn rebinding(answers: &[&'static str]) -> Arc<Rebinding> {
    Arc::new(Rebinding {
        answers: answers.to_vec(),
        asked: AtomicUsize::new(0),
    })
}

#[async_trait::async_trait]
impl Resolve for Rebinding {
    async fn resolve(&self, _: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let turn = self.asked.fetch_add(1, Ordering::SeqCst);
        let ip = self.answers[turn.min(self.answers.len() - 1)];
        if ip.is_empty() {
            return Err(std::io::Error::other("unknown name"));
        }
        Ok(vec![SocketAddr::new(ip.parse().unwrap(), port)])
    }
}

fn guard(allow_loopback: bool) -> Guard {
    Guard {
        allow_http: true,
        allow_loopback,
        ..Guard::default()
    }
}

fn client(guard: &Guard, resolver: Arc<Rebinding>) -> GuardedClient {
    guard.client(Duration::from_secs(5), resolver).unwrap()
}

/// A listener on the loopback and its port.
fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind((LOOPBACK, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn assert_untouched(listener: &TcpListener) {
    let seen = listener.accept().map(|(_, from)| from);
    assert!(seen.is_err(), "a connection was made from {seen:?}");
}

#[tokio::test]
async fn a_name_that_resolves_to_loopback_after_it_was_vetted_is_not_connected_to() {
    let (listener, port) = listener();
    let guard = guard(false);
    let resolver = rebinding(&[PUBLIC, LOOPBACK]);
    let typed = format!("http://rebind.example.com:{port}");
    let kept = guard.vet(&typed, &*resolver).await.unwrap();
    assert_eq!(kept.addrs, [format!("{PUBLIC}:{port}").parse().unwrap()]);

    let request = client(&guard, resolver.clone()).request(Method::GET, &kept.base_url);
    let error = request.unwrap().send().await.unwrap_err();

    assert_eq!(resolver.asked.load(Ordering::SeqCst), 2);
    assert_eq!(Refused::of(&error), Some(Refused::NotAllowed));
    assert!(!format!("{error:?}").contains(LOOPBACK), "{error:?}");
    assert_untouched(&listener);
}

#[tokio::test]
async fn every_new_connection_is_vetted_again() {
    let server = MockServer::start().await;
    let closes = ResponseTemplate::new(200).insert_header("connection", "close");
    Mock::given(any()).respond_with(closes).mount(&server).await;
    let url = format!("http://api.example.com:{}/", server.address().port());
    let client = client(&guard(true), rebinding(&[LOOPBACK, "10.0.0.1", ""]));
    let send = || client.request(Method::GET, &url).unwrap().send();

    assert_eq!(send().await.unwrap().status(), 200);
    let refused = Refused::of(&send().await.unwrap_err());
    assert_eq!(refused, Some(Refused::NotAllowed));
    let refused = Refused::of(&send().await.unwrap_err());
    assert_eq!(refused, Some(Refused::Unresolved));
}

#[tokio::test]
async fn an_error_the_guard_did_not_cause_is_no_refusal() {
    let (listener, port) = listener();
    drop(listener);
    let client = client(&guard(true), rebinding(&[LOOPBACK]));
    let url = format!("http://api.example.com:{port}/");
    let error = client.request(Method::GET, &url).unwrap().send().await;
    assert_eq!(Refused::of(&error.unwrap_err()), None);
}

#[tokio::test]
async fn a_request_to_an_address_never_vetted_is_refused_before_it_is_sent() {
    let (listener, port) = listener();
    let client = client(&guard(false), rebinding(&[PUBLIC]));
    for (url, refusal) in [
        (format!("http://127.0.0.1:{port}/"), Refused::NotAllowed),
        (format!("http://[::1]:{port}/"), Refused::NotAllowed),
        (format!("http://localhost:{port}/"), Refused::NotAllowed),
        ("http://key@api.example.com/".into(), Refused::Shape),
        ("ftp://api.example.com/".into(), Refused::Shape),
    ] {
        assert_eq!(
            client.request(Method::GET, &url).unwrap_err(),
            refusal,
            "{url}"
        );
    }
    let paged = client.request(Method::GET, "http://api.example.com/models?after=x");
    assert!(paged.is_ok(), "a call's own query passes");
    assert_untouched(&listener);
}

#[tokio::test]
async fn a_redirect_from_an_allowed_host_to_a_forbidden_one_is_not_followed() {
    let (listener, port) = listener();
    let server = MockServer::start().await;
    let away = format!("http://localhost:{port}/");
    let moved = ResponseTemplate::new(302).insert_header("location", away.as_str());
    Mock::given(any()).respond_with(moved).mount(&server).await;
    let client = client(&guard(true), rebinding(&[LOOPBACK]));

    let url = format!("http://api.example.com:{}/", server.address().port());
    let request = client.request(Method::GET, &url).unwrap();
    let answer = request.send().await.unwrap();

    assert_eq!(answer.status(), 302);
    assert_untouched(&listener);
}

/// The proxy variables are the process's own, so the request is made in a
/// child process: this test, run again.
#[tokio::test]
async fn a_proxy_of_the_environment_is_not_used() {
    if let Ok(port) = std::env::var(PROXY_CHILD) {
        let client = client(&guard(true), rebinding(&[LOOPBACK]));
        let url = format!("http://api.example.com:{port}/");
        let request = client.request(Method::GET, &url).unwrap();
        assert_eq!(request.send().await.unwrap().status(), 200);
        return;
    }
    let (proxy, proxy_port) = listener();
    let server = MockServer::start().await;
    let answer = ResponseTemplate::new(200);
    Mock::given(any()).respond_with(answer).mount(&server).await;
    let child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_proxy_of_the_environment_is_not_used"])
        .env(PROXY_CHILD, server.address().port().to_string())
        .env("http_proxy", format!("http://{LOOPBACK}:{proxy_port}"))
        .env("all_proxy", format!("http://{LOOPBACK}:{proxy_port}"))
        .env_remove("no_proxy")
        .env_remove("NO_PROXY")
        .output()
        .await
        .unwrap();
    assert_untouched(&proxy);
    assert!(child.status.success(), "{child:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
