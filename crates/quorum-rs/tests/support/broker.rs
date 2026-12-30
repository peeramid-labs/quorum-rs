//! Without the bucket of leases, which an orchestrator makes, an operator's
//! worker waits for ever.

use std::time::Duration;

use async_nats::jetstream::{self, stream};
use quorum_rs::operator_lease::make_lease_bucket;
use quorum_rs::workers::WorkerConfig;

pub const STREAM: &str = "jobs";
pub const API: &str = "api";

pub struct Broker {
    child: std::process::Child,
    url: String,
    _store: tempfile::TempDir,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `None` without `nats-server`.
pub async fn broker() -> Option<Broker> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let store = tempfile::tempdir().unwrap();
    let started = std::process::Command::new("nats-server")
        .args(["-a", "127.0.0.1", "-js", "-p", &port.to_string(), "-sd"])
        .arg(store.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(child) = started else {
        eprintln!("nats-server not available -- skipping test");
        return None;
    };
    let broker = Broker {
        child,
        url: format!("nats://127.0.0.1:{port}"),
        _store: store,
    };
    for _ in 0..100 {
        if let Ok(client) = async_nats::connect(&broker.url).await {
            let jobs = stream::Config {
                name: STREAM.into(),
                subjects: vec!["nsed.*.task.>".into(), format!("{API}.jobs.>")],
                ..Default::default()
            };
            let js = jetstream::new(client);
            js.create_stream(jobs).await.unwrap();
            make_lease_bucket(&js, API).await.unwrap();
            return Some(broker);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("nats-server did not start");
}

impl Broker {
    pub async fn client(&self) -> async_nats::Client {
        async_nats::connect(&self.url).await.unwrap()
    }

    pub fn worker_config(&self) -> WorkerConfig {
        WorkerConfig::new(self.url.clone(), STREAM.into(), "of the operator".into())
            .with_api_prefix(API.into())
    }
}
