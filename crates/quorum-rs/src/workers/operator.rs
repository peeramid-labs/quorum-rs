//! One worker for every agent of an operator.

use super::*;
use crate::agents::{Evaluation, Proposal};
use async_nats::Subscriber;
use std::collections::BTreeMap;
use std::time::Duration;

/// Tasks an operator's agents work on at once, over all jobs, unless
/// [`WorkerConfig::max_concurrent_jobs`] says otherwise. The broker holds the
/// next task back until one of them is answered. It is what the broker allows
/// one agent that runs alone.
pub const OPERATOR_TASKS_AT_ONCE: usize = 1000;

/// Serves every agent of one operator over one connection and one consumer.
///
/// A task is handed to the agent its subject names and runs beside the others,
/// as [`NatsNsedWorker`] runs it, so a slow agent takes up its own tasks'
/// places and no more. A task for an agent that is not there, or that is paused,
/// fails at once. The worker reads no notice of a new job.
pub struct OperatorWorker {
    key: OperatorKey,
    /// Holds the connection, the buckets and the stopped jobs that all agents
    /// share, and answers for an agent that is not there.
    base: NatsNsedWorker,
    /// By the agent's part of the id.
    agents: BTreeMap<String, NatsNsedWorker>,
}

impl OperatorWorker {
    /// Connects for the operator of `key`. The operator's id names the
    /// consumer, in place of [`WorkerConfig::consumer_name`].
    pub async fn connect(
        key: OperatorKey,
        mut config: WorkerConfig,
        telemetry: Option<TelemetryEmitterMux>,
    ) -> Result<Self> {
        let id = ParticipantId::new(key.id(), "absent")?;
        config.consumer_name = id.task_consumer();
        config
            .max_concurrent_jobs
            .get_or_insert(OPERATOR_TASKS_AT_ONCE);
        let absent = Arc::new(Absent {
            id: id.to_string(),
            why: String::new(),
        });
        let base =
            NatsNsedWorker::from_dyn_agent(absent, AgentConfig::default(), config, telemetry)
                .await?;
        Ok(Self {
            key,
            base,
            agents: BTreeMap::new(),
        })
    }

    /// Adds an agent whose name is `{operator}.{agent}`. `with` gives its
    /// worker what the agent needs, such as [`NatsNsedWorker::with_chat`].
    ///
    /// Refused for a name that is taken or another operator's, and for what
    /// only an agent that runs alone has: a response buffer, middleware for the
    /// end of a round or a job, and a `max_concurrent_jobs` of its own.
    pub fn add(
        &mut self,
        agent: Arc<dyn NsedAgent>,
        config: AgentConfig,
        with: impl FnOnce(NatsNsedWorker) -> NatsNsedWorker,
    ) -> Result<()> {
        let base = &self.base;
        let connection = (
            base.nats.clone(),
            base.js.clone(),
            base.processed_kv.clone(),
            base.scratchpad_kv.clone(),
        );
        let (shared, telemetry) = (base.config.clone(), base.telemetry.clone());
        let worker = NatsNsedWorker::on_connection(agent, config, shared, telemetry, connection)?;
        let mut worker = with(worker).with_operator_key(&self.key)?;
        if worker.response_buffer.is_some()
            || worker.completion_mw.is_some()
            || worker.job_complete_mw.is_some()
            || worker.agent_config.max_concurrent_jobs.is_some()
        {
            anyhow::bail!(
                "'{}' has a response buffer, middleware for the end of a round or a job, or a \
                 `max_concurrent_jobs`, which an operator's agent cannot have",
                worker.agent_id
            );
        }
        worker.stops = base.stops.clone();
        let name = worker.participant.agent().to_string();
        if self.agents.contains_key(&name) {
            anyhow::bail!("'{}' is added twice", worker.agent_id);
        }
        self.agents.insert(name, worker);
        Ok(())
    }

    /// Serves the agents until it is dropped. It ends with an error when the
    /// broker takes no subscription.
    pub async fn run(&self) -> Result<()> {
        let prefix = &self.base.config.subject_prefix;
        let nats = &self.base.nats;
        let stops = nats
            .subscribe(format!("{prefix}.*.result.event.job_stop"))
            .await?;
        let calls = nats
            .subscribe(format!(
                "{prefix}.agent.{}.*.{PASSTHROUGH_SUBJECT_SUFFIX}",
                self.key.id()
            ))
            .await?;
        self.serve(stops, calls).await;
        Ok(())
    }

    async fn serve(&self, mut stops: Subscriber, mut calls: Subscriber) {
        loop {
            if let Err(e) = self.serve_tasks(&mut stops, &mut calls).await {
                warn!(
                    operator = self.key.id(),
                    "tasks not read, trying again: {e}"
                );
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn serve_tasks(&self, stops: &mut Subscriber, calls: &mut Subscriber) -> Result<()> {
        let prefix = &self.base.config.subject_prefix;
        let filter = format!("{prefix}.*.task.{}.>", self.key.id());
        let (_, consumer) = self.base.task_consumer(filter).await?;
        let mut tasks = consumer.messages().await?;
        loop {
            tokio::select! {
                task = tasks.next() => match task {
                    Some(task) => self.start(task?),
                    None => anyhow::bail!("the consumer closed"),
                },
                Some(stop) = stops.next() => {
                    let job = session_id_from_subject(&stop.subject, prefix);
                    info!(operator = self.key.id(), %job, "job stopped, dropping its tasks");
                    self.base.stops.stop(&job);
                }
                Some(call) = calls.next() => {
                    let worker = self.agent(agent_of(&call.subject));
                    tokio::spawn(async move { worker.handle_passthrough(call).await });
                }
            }
        }
    }

    fn start(&self, task: jetstream::Message) {
        let worker = self.agent(agent_of(&task.subject));
        tokio::spawn(async move {
            if let Err(e) = worker.handle_message(task).await {
                error!("Failed to process task: {e:?}");
            }
        });
    }

    /// The worker of the agent called `name`, or one that fails what it is
    /// given and says why.
    fn agent(&self, name: &str) -> NatsNsedWorker {
        let why = match self.agents.get(name) {
            Some(worker) if !worker.is_paused() => return worker.clone(),
            Some(_) => format!("agent '{name}' is paused"),
            None => format!("operator {} lists no agent '{name}'", self.key.id()),
        };
        let id = format!("{}.{name}", self.key.id());
        let absent = Arc::new(Absent {
            id: id.clone(),
            why,
        });
        NatsNsedWorker {
            agent: absent.clone(),
            chat_agent: Some(absent),
            agent_id: id,
            ..self.base.clone()
        }
    }
}

/// The agent's part in a subject that ends in `{agent}.{action}`.
fn agent_of(subject: &str) -> &str {
    subject.rsplit('.').nth(1).unwrap_or_default()
}

/// Stands in for an agent that cannot answer.
#[derive(Debug, Clone)]
struct Absent {
    id: String,
    why: String,
}

#[async_trait]
impl NsedAgent for Absent {
    async fn propose(&self, _: &AgentContext) -> Result<Proposal> {
        anyhow::bail!("{}", self.why)
    }

    async fn evaluate(&self, _: &AgentContext) -> Result<Vec<(String, Evaluation)>> {
        anyhow::bail!("{}", self.why)
    }

    fn name(&self) -> String {
        self.id.clone()
    }
}

#[async_trait]
impl ChatCapable for Absent {
    async fn chat(
        &self,
        _: Vec<async_openai::types::ChatCompletionRequestMessage>,
    ) -> Result<String> {
        anyhow::bail!("{}", self.why)
    }
}
