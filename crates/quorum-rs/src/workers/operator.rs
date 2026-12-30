//! One worker for every agent of an operator.

use super::*;
use crate::agents::{Evaluation, Proposal};
use crate::llms::AiModel;
use crate::operator_lease::{LeaseLost, OperatorLease};
use crate::operator_list::{
    ListError, OperatorBeat, OperatorList, next_revision, send_beat, send_list,
};
use crate::providers::key_agents::KeyAgent;
use async_nats::Subscriber;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Tasks an operator's agents work on at once, over all jobs, unless
/// [`WorkerConfig::max_concurrent_jobs`] says otherwise. The broker holds the
/// next task back until one of them is answered. It is what the broker allows
/// one agent that runs alone.
pub const OPERATOR_TASKS_AT_ONCE: usize = 1000;

const BEAT_INTERVAL: Duration = Duration::from_secs(10);

/// Serves every agent of one operator over one connection and one consumer.
///
/// A task is handed to the agent its subject names and runs beside the others,
/// as [`NatsNsedWorker`] runs it, so a slow agent takes up its own tasks'
/// places and no more. A task for an agent that is not there, or that is paused,
/// fails at once. The worker reads no notice of a new job: an agent
/// says that it is in a job when its first task arrives.
///
/// The agents are announced in one [`OperatorList`], and one [`OperatorBeat`]
/// every ten seconds stands for all of them.
pub struct OperatorWorker {
    key: OperatorKey,
    /// Holds the connection, the buckets and the stopped jobs that all agents
    /// share, and answers for an agent that is not there.
    base: NatsNsedWorker,
    /// By the agent's part of the id.
    agents: BTreeMap<String, NatsNsedWorker>,
    /// When each agent last got a task of each job.
    joined: Mutex<HashMap<(String, String), Instant>>,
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
            joined: Mutex::default(),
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

    /// Adds each of `agents`, made by `make` from its configuration and its
    /// model, with its chat. One that cannot be made or added is left out: it
    /// comes back by its name with the reason.
    pub fn add_each<A: NsedAgent + ChatCapable + 'static>(
        &mut self,
        agents: Vec<KeyAgent>,
        make: impl Fn(AgentConfig, Box<dyn AiModel>) -> Result<A>,
        with: impl Fn(NatsNsedWorker) -> NatsNsedWorker,
    ) -> Vec<(String, anyhow::Error)> {
        let mut left_out = Vec::new();
        for KeyAgent { config, model } in agents {
            let name = config.name.clone();
            let added = make(config.clone(), model).and_then(|agent| {
                let agent = Arc::new(agent);
                let chat = agent.clone();
                self.add(agent, config, |worker| with(worker.with_chat(chat)))
            });
            if let Err(e) = added {
                left_out.push((name, e));
            }
        }
        left_out
    }

    /// Waits for the operator's lease, then announces and serves the agents
    /// until `shutdown` is cancelled. It then drops their tasks, which the next
    /// process is given, and releases the lease.
    ///
    /// It ends with a [`LeaseLost`], which `downcast_ref` finds in the error,
    /// when it could not renew the lease in time. Its tasks are dropped without
    /// an answer, and the process must end now, because its connection may
    /// still hold answers that would go out late. It ends with another error
    /// when the broker takes no subscription, or when the list can never be
    /// sent, for one because it is too large.
    pub async fn run(&self, shutdown: CancellationToken) -> Result<()> {
        let api_prefix = &self.base.config.api_prefix;
        let mut lease = OperatorLease::new(self.base.js.clone(), api_prefix, self.key.id());
        let mut running = JoinSet::new();
        let ended = tokio::select! {
            () = shutdown.cancelled() => Ok(()),
            ended = self.run_leased(&mut lease, &mut running) => ended,
        };
        if !ended.as_ref().is_err_and(|e| e.is::<LeaseLost>()) {
            running.shutdown().await;
            // What was answered goes out before another process may answer.
            let _ = self.base.nats.flush().await;
            lease.release().await;
        }
        ended
    }

    async fn run_leased(&self, lease: &mut OperatorLease, running: &mut JoinSet<()>) -> Result<()> {
        lease.take().await;
        tokio::select! {
            lost = lease.keep() => Err(lost.into()),
            ended = self.run_agents(running) => ended,
        }
    }

    async fn run_agents(&self, running: &mut JoinSet<()>) -> Result<()> {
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
        tokio::select! {
            ended = self.announce() => ended,
            () = self.serve(stops, calls, running) => Ok(()),
        }
    }

    async fn announce(&self) -> Result<()> {
        let mut agents = Vec::new();
        for (name, worker) in &self.agents {
            agents.push(AgentHeartbeat {
                agent_id: name.clone(),
                ..worker.heartbeat().await
            });
        }
        let list = OperatorList::new(&self.key, next_revision(0), agents)?;
        let (nats, api_prefix) = (&self.base.nats, &self.base.config.api_prefix);
        // A broker the client connects to anew may have lost the list.
        let mut kept_on_connect = 0;
        let mut interval = tokio::time::interval(BEAT_INTERVAL);
        loop {
            interval.tick().await;
            let connect = nats.statistics().connects.load(Ordering::Relaxed);
            if kept_on_connect != connect {
                match send_list(&self.base.js, api_prefix, &list).await {
                    Ok(()) => kept_on_connect = connect,
                    Err(e @ ListError::Nats(_)) => {
                        warn!(operator = self.key.id(), "list not kept yet: {e}");
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let beat = OperatorBeat {
                operator: list.operator.clone(),
                revision: list.revision,
                down: self.down(),
            };
            if let Err(e) = send_beat(nats, api_prefix, &beat).await {
                warn!(operator = self.key.id(), "beat not sent: {e}");
            }
        }
    }

    fn down(&self) -> Vec<String> {
        let now = chrono::Utc::now().timestamp_millis() as u64;
        let is_down = |worker: &NatsNsedWorker| {
            let until = worker.model_down_until_ms.load(Ordering::Relaxed);
            worker.is_paused() || model_down_active(until, now)
        };
        let down = self.agents.iter().filter(|(_, worker)| is_down(worker));
        down.map(|(name, _)| name.clone()).collect()
    }

    async fn serve(&self, mut stops: Subscriber, mut calls: Subscriber, running: &mut JoinSet<()>) {
        loop {
            if let Err(e) = self.serve_tasks(&mut stops, &mut calls, running).await {
                warn!(
                    operator = self.key.id(),
                    "tasks not read, trying again: {e}"
                );
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn serve_tasks(
        &self,
        stops: &mut Subscriber,
        calls: &mut Subscriber,
        running: &mut JoinSet<()>,
    ) -> Result<()> {
        let prefix = &self.base.config.subject_prefix;
        let filter = format!("{prefix}.*.task.{}.>", self.key.id());
        let (_, consumer) = self.base.task_consumer(filter).await?;
        let mut tasks = consumer.messages().await?;
        loop {
            tokio::select! {
                task = tasks.next() => match task {
                    Some(task) => self.start(task?, running),
                    None => anyhow::bail!("the consumer closed"),
                },
                Some(stop) = stops.next() => {
                    if let Some(job) = stop::stopped_job(&stop, prefix) {
                        info!(operator = self.key.id(), %job, "job stopped, dropping its tasks");
                        self.base.stops.stop(&job);
                    }
                }
                Some(call) = calls.next() => {
                    let worker = self.agent(agent_of(&call.subject));
                    running.spawn(async move { worker.handle_passthrough(call).await });
                }
                Some(_) = running.join_next() => {}
            }
        }
    }

    fn start(&self, task: jetstream::Message, running: &mut JoinSet<()>) {
        let name = agent_of(&task.subject);
        let worker = self.agent(name);
        let job = session_id_from_subject(&task.subject, &self.base.config.subject_prefix);
        let joins = self.agents.contains_key(name) && self.is_first_task(&job, name);
        running.spawn(async move {
            if joins && !worker.stops.start(&job).token.is_cancelled() {
                let manifest = JobManifest {
                    job_id: job,
                    task_description: "first task".to_string(),
                    agents: vec![worker.agent_id.clone()],
                    rounds: 0,
                    timestamp: 0,
                };
                if let Err(e) = worker.join(&manifest).await {
                    warn!(agent_id = %worker.agent_id, "failed to say it is in the job: {e}");
                }
            }
            if let Err(e) = worker.handle_message(task).await {
                error!("Failed to process task: {e:?}");
            }
        });
    }

    /// Forgets a job after the time a stopped one is remembered for.
    fn is_first_task(&self, job: &str, agent: &str) -> bool {
        let keep = Duration::from_secs(self.base.config.stopped_job_retention_secs);
        let mut joined = self.joined.lock().unwrap_or_else(|e| e.into_inner());
        joined.retain(|_, last| last.elapsed() < keep);
        let seat = (job.to_string(), agent.to_string());
        joined.insert(seat, Instant::now()).is_none()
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
