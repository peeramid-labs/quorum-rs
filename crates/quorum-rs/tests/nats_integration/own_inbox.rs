//! A named connection takes its answers under a prefix of its own, on a
//! credential that allows every inbox and on one held to that prefix. The broker
//! is a `nats-server` that checks user JWTs; the tests skip without the binary.

use std::process::{Child, Command, Stdio};
use std::time::Duration;

use async_nats::jetstream::{self, consumer::pull, kv, object_store};
use base64::Engine as _;
use futures::StreamExt as _;
use nkeys::KeyPair;
use quorum_rs::nats_utils::{
    NatsAuth, connect_nats, connect_nats_as, format_nats_creds, inbox_prefix,
};
use quorum_rs::status::agent_events::{STREAM_NAME, SUBJECT_ROOT};
use quorum_rs::user_tools::{
    DeliberationPhase, JobSeats, PendingToolCall, ToolCallRelay, ToolCallStatus, UserToolHandler,
    toolcalls_bucket_name,
};
use quorum_rs::workers::PASSTHROUGH_SUBJECT_SUFFIX;
use serde_json::{Value, json};

use crate::common::*;

/// A broker of its own whose account key signs the users' credentials.
struct Broker {
    server: Child,
    url: String,
    account: KeyPair,
    dir: tempfile::TempDir,
}

impl Drop for Broker {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("refused by the server: {:#?}", self.refused());
        }
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

/// A NATS JWT for `subject` signed by `issuer`.
fn jwt(issuer: &KeyPair, subject: &KeyPair, nats: Value) -> String {
    let part = |value: Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string().as_bytes())
    };
    let signed = format!(
        "{}.{}",
        part(json!({"typ": "JWT", "alg": "ed25519-nkey"})),
        part(json!({
            "jti": unique_id(),
            "iat": 1,
            "iss": issuer.public_key(),
            "name": "test",
            "sub": subject.public_key(),
            "nats": nats,
        })),
    );
    let signature = issuer.sign(signed.as_bytes()).expect("sign");
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature);
    format!("{signed}.{signature}")
}

impl Broker {
    async fn start() -> Option<Self> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .ok()?
            .local_addr()
            .ok()?
            .port();
        let dir = tempfile::tempdir().ok()?;
        let operator = KeyPair::new_operator();
        let account = KeyPair::new_account();
        let operator_jwt = jwt(
            &operator,
            &operator,
            json!({"type": "operator", "version": 2}),
        );
        let account_jwt = jwt(
            &operator,
            &account,
            json!({"type": "account", "version": 2, "limits": {
                "subs": -1, "data": -1, "payload": -1, "imports": -1, "exports": -1,
                "wildcards": true, "conn": -1, "leaf": -1,
                "mem_storage": -1, "disk_storage": -1, "streams": -1, "consumer": -1,
            }}),
        );
        let system = KeyPair::new_account();
        let system_jwt = jwt(&operator, &system, json!({"type": "account", "version": 2}));
        let conf = dir.path().join("nats.conf");
        std::fs::write(
            &conf,
            format!(
                "listen: \"127.0.0.1:{port}\"\njetstream {{ store_dir: {:?} }}\n\
                 operator: {operator_jwt}\nresolver: MEMORY\n\
                 system_account: {system}\n\
                 resolver_preload: {{ {account}: {account_jwt}, {system}: {system_jwt} }}\n",
                dir.path().join("js").display().to_string(),
                account = account.public_key(),
                system = system.public_key(),
            ),
        )
        .ok()?;
        let log = dir.path().join("log");
        let Ok(server) = Command::new("nats-server")
            .arg("-c")
            .arg(&conf)
            .arg("-l")
            .arg(&log)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
        else {
            eprintln!("nats-server not available -- skipping test");
            return None;
        };
        let broker = Self {
            server,
            url: format!("nats://127.0.0.1:{port}"),
            account,
            dir,
        };
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                return Some(broker);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "nats-server did not listen on {port}: {}",
            std::fs::read_to_string(log).unwrap_or_default()
        );
    }

    /// Credentials of a user who may subscribe to `hears`, publish to `says`
    /// and answer whoever asks it, once each and within the hour.
    fn credential(&self, hears: &[String], says: &[String]) -> NatsAuth {
        let user = KeyPair::new_user();
        let token = jwt(
            &self.account,
            &user,
            json!({"type": "user", "version": 2, "subs": -1, "data": -1, "payload": -1,
                "sub": {"allow": hears}, "pub": {"allow": says},
                "resp": {"max": 1, "ttl": Duration::from_secs(3600).as_nanos() as u64}}),
        );
        NatsAuth {
            inline_creds: Some(format_nats_creds(&token, &user.seed().expect("seed"))),
            ..Default::default()
        }
    }

    async fn admin(&self) -> async_nats::Client {
        let all = [">".to_string()];
        connect_nats(&self.url, Some(&self.credential(&all, &all)))
            .await
            .expect("admin connects")
    }

    /// `name` with a credential that hears its own prefix alone and may publish
    /// to `says`.
    async fn held(&self, name: &str, says: &[&str]) -> async_nats::Client {
        let says: Vec<String> = says.iter().map(|s| s.to_string()).collect();
        connect_nats_as(&self.url, Some(&self.credential(&[own(name)], &says)), name)
            .await
            .expect("a held connection opens")
    }

    /// The publishes and subscriptions the server refused.
    fn refused(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("log"))
            .expect("the server's log")
            .lines()
            .filter(|line| line.contains("Violation"))
            .map(str::to_string)
            .collect()
    }
}

/// What a credential held to `name`'s prefix may subscribe to.
fn own(name: &str) -> String {
    format!("{}.>", inbox_prefix(name))
}

/// Fails instead of hanging when an answer never comes.
async fn answered<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("no answer: {what}"))
}

/// Answers every request on `subject` with its payload.
async fn echo(client: &async_nats::Client, subject: &'static str) {
    let mut asked = client.subscribe(subject).await.expect("subscribe");
    client.flush().await.expect("flush");
    let client = client.clone();
    tokio::spawn(async move {
        while let Some(message) = asked.next().await {
            if let Some(reply) = message.reply {
                let _ = client.publish(reply, message.payload).await;
            }
        }
    });
}

#[tokio::test]
async fn a_held_connection_gets_every_kind_of_answer_and_another_hears_none_of_them() {
    let Some(broker) = Broker::start().await else {
        return;
    };
    let admin = broker.admin().await;
    let js = jetstream::new(admin.clone());
    echo(&admin, "echo").await;
    js.create_stream(jetstream::stream::Config {
        name: "tasks".into(),
        subjects: vec!["task.>".into()],
        ..Default::default()
    })
    .await
    .expect("stream")
    .create_consumer(pull::Config {
        durable_name: Some("first".into()),
        ..Default::default()
    })
    .await
    .expect("consumer");
    js.publish("task.first", "the task".into())
        .await
        .expect("publish")
        .await
        .expect("stored");
    let settings = js
        .create_key_value(kv::Config {
            bucket: "settings".into(),
            ..Default::default()
        })
        .await
        .expect("bucket");
    settings.put("region", "north".into()).await.expect("put");
    let objects = js
        .create_object_store(object_store::Config {
            bucket: "objects".into(),
            ..Default::default()
        })
        .await
        .expect("object store");
    objects
        .put("object", &mut &b"bytes"[..])
        .await
        .expect("put object");

    // A name that starts with the other's: `first` must not cover `first-2`.
    let second = broker.held("first-2", &[]).await;
    let mut heard = Vec::new();
    for subject in [">", "_INBOX.>", &own("first"), &own("first-2")] {
        heard.push(second.subscribe(subject.to_string()).await.expect("sent"));
    }
    second.flush().await.expect("flush");
    let mut heard = futures::stream::select_all(heard);

    let first = broker
        .held(
            "first",
            &[
                "echo",
                "$JS.API.CONSUMER.INFO.tasks.first",
                "$JS.API.CONSUMER.MSG.NEXT.tasks.first",
                "$JS.ACK.tasks.first.>",
                "$JS.API.STREAM.INFO.KV_settings",
                "$JS.API.DIRECT.GET.KV_settings.>",
                "$JS.API.CONSUMER.CREATE.KV_settings",
                "$JS.API.STREAM.INFO.OBJ_objects",
                "$JS.API.STREAM.MSG.GET.OBJ_objects",
                "$JS.API.CONSUMER.CREATE.OBJ_objects",
            ],
        )
        .await;
    let reply = answered("a request", first.request("echo", "ping".into()))
        .await
        .expect("answered");
    assert_eq!(reply.payload, "ping");
    assert!(
        reply
            .subject
            .starts_with(&format!("{}.", inbox_prefix("first")))
    );

    let first_js = jetstream::new(first);
    let consumer: jetstream::consumer::PullConsumer = answered(
        "a consumer",
        first_js.get_consumer_from_stream("first", "tasks"),
    )
    .await
    .expect("consumer");
    let mut pulled = consumer
        .fetch()
        .max_messages(1)
        .messages()
        .await
        .expect("pull");
    let task = answered("a pulled message", pulled.next())
        .await
        .expect("one message")
        .expect("delivered");
    assert_eq!(task.payload, "the task");
    answered("an acknowledgement", task.double_ack())
        .await
        .expect("acknowledged");

    let settings = answered("a bucket", first_js.get_key_value("settings"))
        .await
        .expect("bucket");
    let region = answered("a setting", settings.get("region"))
        .await
        .expect("read");
    assert_eq!(region.expect("a setting"), "north");
    let mut keys = answered("the keys", settings.keys()).await.expect("keys");
    let key = answered("a key", keys.next()).await.expect("one key");
    assert_eq!(key.expect("key"), "region");

    let objects = answered("an object store", first_js.get_object_store("objects"))
        .await
        .expect("object store");
    let mut object = answered("an object", objects.get("object"))
        .await
        .expect("object");
    let mut bytes = Vec::new();
    answered(
        "the object's bytes",
        tokio::io::AsyncReadExt::read_to_end(&mut object, &mut bytes),
    )
    .await
    .expect("bytes");
    assert_eq!(bytes, b"bytes");

    // Sent last, on the one subject the second connection may hear: whatever
    // else it was sent would have come before.
    admin
        .publish(format!("{}.last", inbox_prefix("first-2")), "last".into())
        .await
        .expect("publish");
    admin.flush().await.expect("flush");
    let only = answered("its own inbox", heard.next()).await.expect("one");
    assert_eq!(only.payload, "last", "heard on {}", only.subject);
    let refused = broker.refused();
    assert_eq!(refused.len(), 3, "all but its own: {refused:#?}");
}

#[tokio::test]
async fn a_connection_on_the_prefix_of_another_gets_no_answer() {
    let Some(broker) = Broker::start().await else {
        return;
    };
    echo(&broker.admin().await, "echo").await;
    let auth = broker.credential(&[own("first")], &["echo".into()]);
    for (name, answer) in [("first", true), ("second", false)] {
        let client = connect_nats_as(&broker.url, Some(&auth), name)
            .await
            .expect("connects");
        let reply = tokio::time::timeout(
            Duration::from_secs(2),
            client.request("echo", "ping".into()),
        )
        .await;
        assert_eq!(matches!(reply, Ok(Ok(_))), answer, "{name}: {reply:?}");
    }
}

/// What a worker called `name` publishes, by subject and by the API calls on its
/// own buckets, the stream and its consumers.
fn worker_says(name: &str, stream: &str, sp: &str, ap: &str) -> Vec<String> {
    let mut says = vec![
        format!("{sp}.*.result.*.{name}.*"),
        format!("{sp}.*.result.event.*"),
        format!("{ap}.agent.heartbeat.{name}"),
        format!("{ap}.jobs.ack.*.{name}"),
        "$JS.API.INFO".to_string(),
        format!("$JS.API.STREAM.INFO.{STREAM_NAME}"),
        format!("$JS.API.STREAM.CREATE.{STREAM_NAME}"),
        format!("{SUBJECT_ROOT}.{name}"),
        format!("$JS.API.STREAM.INFO.{stream}"),
        format!("$JS.API.CONSUMER.*.{stream}.>"),
        format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.>"),
        format!("$JS.ACK.{stream}.>"),
    ];
    for bucket in ["nsed_proc", "nsed_local_mem"] {
        let bucket = format!("{bucket}_{name}");
        says.extend([
            format!("$JS.API.STREAM.CREATE.KV_{bucket}"),
            format!("$JS.API.STREAM.INFO.KV_{bucket}"),
            format!("$JS.API.DIRECT.GET.KV_{bucket}.>"),
            format!("$KV.{bucket}.>"),
        ]);
    }
    says
}

#[tokio::test]
async fn a_worker_serves_on_its_own_prefix_with_either_credential() {
    let Some(broker) = Broker::start().await else {
        return;
    };
    let admin = broker.admin().await;
    let js = jetstream::new(admin.clone());
    for held in [false, true] {
        let uid = unique_id();
        let name = format!("inbox_agent_{uid}");
        let stream = format!("test_stream_{uid}");
        let (sp, ap) = (subject_prefix(&uid), api_prefix(&uid));
        create_test_stream(&js, &stream, &format!("{sp}.*.task"), &ap)
            .await
            .expect("stream");
        let mut says = worker_says(&name, &stream, &sp, &ap);
        let inbox = if held {
            own(&name)
        } else {
            says.push("_INBOX.>".to_string());
            "_INBOX.>".to_string()
        };
        let hears = [
            inbox,
            format!("{sp}.*.task.{name}.*"),
            format!("{sp}.*.result.event.*"),
            format!("{sp}.agent.{name}.*"),
            format!("{ap}.>"),
        ];
        let mut config = test_worker_config(&uid, &name);
        config.nats_url = broker.url.clone();
        config.nats_auth = Some(broker.credential(&hears, &says));
        let agent = MockAgent {
            agent_name: name.clone(),
        };

        let mut inboxes = admin.subscribe(own(&name)).await.expect("subscribe");
        let mut results = admin
            .subscribe(format!("{sp}.job.result.1.{name}.propose"))
            .await
            .expect("subscribe");
        admin.flush().await.expect("flush");
        let worker = answered(
            "the worker's buckets",
            quorum_rs::workers::NatsNsedWorker::new(agent, test_agent_config(&name), config, None),
        )
        .await
        .unwrap_or_else(|e| panic!("held={held}: {e:#}"));
        answered("an answer under the worker's prefix", inboxes.next())
            .await
            .expect("one");

        let running = tokio::spawn(async move { worker.run().await });
        let task = serde_json::to_vec(&test_propose_context("job")).expect("task");
        js.publish(format!("{sp}.job.task.{name}.propose"), task.into())
            .await
            .expect("publish")
            .await
            .expect("stored");
        let result = answered("the worker's result", results.next())
            .await
            .expect("a result");
        let proposal: quorum_rs::Proposal =
            serde_json::from_slice(&result.payload).expect("a proposal");
        assert!(proposal.content.contains(&name), "held={held}");
        let direct = format!("{sp}.agent.{name}.{PASSTHROUGH_SUBJECT_SUFFIX}");
        answered("a direct call", admin.request(direct, "{}".into()))
            .await
            .expect("the worker replies to the caller's inbox");
        running.abort();
    }
    assert_eq!(broker.refused(), Vec::<String>::new());
}

/// The agent `first` sits in the job `job`, and nobody else anywhere.
struct FirstInJob;

#[async_trait::async_trait]
impl JobSeats for FirstInJob {
    async fn seated(&self, job: &str, agent: &str) -> anyhow::Result<bool> {
        Ok((job, agent) == ("job", "first"))
    }
}

#[tokio::test]
async fn the_relay_brings_an_answer_to_a_held_connection() {
    let Some(broker) = Broker::start().await else {
        return;
    };
    let admin = broker.admin().await;
    let js = jetstream::new(admin.clone());
    let store = js
        .create_key_value(kv::Config {
            bucket: toolcalls_bucket_name("nsed", "job"),
            history: 5,
            ..Default::default()
        })
        .await
        .expect("bucket");
    let relay = ToolCallRelay::new(admin.clone(), js, "nsed", std::sync::Arc::new(FirstInJob))
        .serve()
        .await
        .expect("relay");
    let mut calls = store.watch_all().await.expect("watch");
    tokio::spawn(async move {
        while let Some(Ok(entry)) = calls.next().await {
            let mut call: PendingToolCall = serde_json::from_slice(&entry.value).expect("a call");
            if call.status == ToolCallStatus::Pending {
                call.status = ToolCallStatus::Responded;
                call.result = Some("sunny".into());
                let call = serde_json::to_vec(&call).expect("call").into();
                store
                    .update(&entry.key, call, entry.revision)
                    .await
                    .expect("answer");
            }
        }
    });

    let held = broker.held("first", &["nsed.*.toolcall.first"]).await;
    let held_js = jetstream::new(held.clone());
    let handler = UserToolHandler::new(held, held_js, "job".into(), "first".into(), 60.0)
        .with_subject_prefix("nsed".into())
        .with_finalization_reserve(1.0, 0.01);
    let answer = answered(
        "a tool call",
        handler.handle_call("user_weather", "{}", 1, DeliberationPhase::Proposing),
    )
    .await;
    assert!(answer.contains("sunny"), "{answer}");
    relay.abort();
}

#[test]
fn two_names_never_overlap() {
    let long = "a".repeat(5000);
    let names = [
        "",
        "a",
        "ab",
        "A",
        "a_b",
        "a-b",
        "a.b",
        "a b",
        "a/b",
        "a*",
        "a>",
        "a=2Eb",
        "=",
        "==",
        "ü",
        "u",
        &long,
        &format!("{long}b"),
        &long[..64],
        &long[..65],
    ];
    for (i, name) in names.iter().enumerate() {
        let prefix = inbox_prefix(name);
        let token = prefix.strip_prefix("_INBOX.").expect("under _INBOX");
        assert!(
            token.len() < 100
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-=".contains(&b)),
            "{token} is not one plain token"
        );
        for (j, other) in names.iter().enumerate() {
            let covered = format!("{prefix}.x").starts_with(own(other).trim_end_matches('>'));
            assert_eq!(covered, i == j, "{other:?} and {name:?}");
        }
    }
    assert_eq!(inbox_prefix("operator-1"), "_INBOX.operator-1");
}
