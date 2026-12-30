//! The agents of one operator, made from its provider's record, its key and a
//! model with its settings for each. They share one client: one limit on
//! requests, and one copy of the key in memory.
//!
//! [`KeyAgents::list`] gives each agent's configuration and model, from which
//! the caller makes the agent, and
//! [`OperatorWorker::add_each`](crate::workers::OperatorWorker::add_each)
//! serves them. What it is given of a customer's key, its models' names and
//! the settings of added agents among it, is taken as the customer's own
//! input: an agent with a value out of bounds is left out, and the others are
//! made.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::ModelOffer;
use super::model_availability::{Availability, is_model_id};
use super::records::ProviderRecord;
use crate::address_guard::{Guard, Resolve};
use crate::agents::AgentConfig;
use crate::llms::answer::AnswerLimits;
use crate::llms::{AiModel, ChatCompletionResult, LlmError, OpenAICompatibleModel, RequestConfig};
use crate::operator_key::OperatorKey;
use crate::own_keys::{AddedAgent, Limits, Secret};
use crate::participant_id::ParticipantId;

/// Tokens a model may be said to hold, both ends included. A window a
/// provider's list states above it is cut to it; one below it is no window.
const CONTEXT_WINDOW: std::ops::RangeInclusive<i32> = 1_000..=10_000_000;
/// Tokens an agent may be told to answer with.
const MAX_TOKENS: std::ops::RangeInclusive<i32> = 1..=1_000_000;
const TEMPERATURE: std::ops::RangeInclusive<f32> = 0.0..=2.0;
/// Letters of a word such as `medium`.
const MAX_EFFORT_CHARS: usize = 16;

/// Whose the key is. Whoever makes the agents says it: an address does not
/// tell.
///
/// The agents of the deployment's key report the cost its provider states and
/// the prices it lists. A customer pays the provider and may have chosen its
/// address, so the agents of a customer's key report neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOf {
    Deployment,
    Customer,
}

/// A provider as one operator reaches it.
pub struct KeyedProvider {
    pub record: ProviderRecord,
    pub key: Secret,
    pub key_of: KeyOf,
    /// The limits set for this key; the record's apply where it sets none.
    pub limits: Limits,
    /// The rules the provider's address is held to at every connection.
    pub guard: Guard,
    pub resolver: Arc<dyn Resolve>,
}

/// What an agent is made from.
#[derive(Debug, Clone)]
pub struct KeyAgent {
    pub config: AgentConfig,
    /// Answers on the operator's one client.
    pub model: Box<dyn AiModel>,
}

/// The agents made, and by its place in what was given each one that was not.
#[derive(Debug, Default)]
pub struct Listed {
    pub agents: Vec<KeyAgent>,
    pub unfit_offers: Vec<(usize, Unfit)>,
    pub unfit_added: Vec<(usize, Unfit)>,
}

/// Why no agent was made. It quotes nothing it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unfit {
    #[error("its name is no part of an agent's id")]
    Name,
    #[error("another agent has its name")]
    Taken,
    #[error("the key reaches no such chat model")]
    Model,
    #[error("its {0} is out of bounds")]
    Setting(&'static str),
}

/// An operator's agents to be, whatever models its key reaches.
#[derive(Debug, Clone)]
pub struct KeyAgents {
    operator: String,
    provider: String,
    model: OneClient,
    template: AgentConfig,
}

impl KeyAgents {
    /// For the operator of `operator`. `template` is what its agents have in
    /// common; their names, models, windows and prices are set here.
    pub fn new(
        operator: &OperatorKey,
        provider: KeyedProvider,
        template: AgentConfig,
    ) -> reqwest::Result<Self> {
        let KeyedProvider { record, key, .. } = provider;
        // A shorter time would cut an answer before its own limit does.
        let http = provider
            .guard
            .client(AnswerLimits::GUARDED.whole, provider.resolver)?;
        let client = OpenAICompatibleModel::for_record(&record, key, &provider.limits, http);
        Ok(Self {
            operator: operator.id().to_string(),
            provider: record.name,
            model: OneClient {
                client: Arc::new(client),
                key_of: provider.key_of,
            },
            template,
        })
    }

    /// An agent for each chat model of `offers` and for each of `added`.
    pub fn list(&self, offers: &[ModelOffer], added: &[AddedAgent]) -> Listed {
        let mut listed = Listed::default();
        let mut taken = HashSet::new();
        let mut take = |made: Result<AgentConfig, Unfit>| {
            let config = made?;
            if !taken.insert(config.name.clone()) {
                return Err(Unfit::Taken);
            }
            listed.agents.push(KeyAgent {
                config,
                model: Box::new(self.model.clone()),
            });
            Ok(())
        };
        let served = |offer: &&ModelOffer| {
            offer.answers_chat() && offer.availability != Availability::Unavailable
        };
        let mut models = HashMap::new();
        for (at, offer) in offers.iter().enumerate().filter(|(_, o)| served(o)) {
            models.entry(offer.id.as_str()).or_insert(offer);
            if let Err(why) = take(self.of_model(offer)) {
                listed.unfit_offers.push((at, why));
            }
        }
        for (at, agent) in added.iter().enumerate() {
            let offer = models.get(agent.model.as_str()).ok_or(Unfit::Model);
            if let Err(why) = take(offer.and_then(|offer| self.of_added(agent, offer))) {
                listed.unfit_added.push((at, why));
            }
        }
        listed
    }

    fn of_model(&self, offer: &ModelOffer) -> Result<AgentConfig, Unfit> {
        if !is_model_id(&offer.id) {
            return Err(Unfit::Model);
        }
        let name = ParticipantId::for_model(&self.operator, &offer.id);
        let price = |stated: Option<f64>| stated.filter(|_| self.model.reports_cost());
        let window = offer
            .context_window
            .filter(|window| *window >= i64::from(*CONTEXT_WINDOW.start()))
            .map(|window| window.min(i64::from(*CONTEXT_WINDOW.end())) as i32);
        Ok(AgentConfig {
            name: name.map_err(|_| Unfit::Name)?.to_string(),
            provider_id: self.provider.clone(),
            model_name: offer.id.clone(),
            context_window: window.unwrap_or(self.template.context_window),
            input_price_per_mtok: price(offer.input_price_per_mtok),
            output_price_per_mtok: price(offer.output_price_per_mtok),
            cached_input_price_per_mtok: None,
            ..self.template.clone()
        })
    }

    fn of_added(&self, agent: &AddedAgent, offer: &ModelOffer) -> Result<AgentConfig, Unfit> {
        fn within<T: PartialOrd + Copy>(
            name: &'static str,
            bounds: &std::ops::RangeInclusive<T>,
            set: Option<T>,
            else_: T,
        ) -> Result<T, Unfit> {
            match set {
                Some(value) if !bounds.contains(&value) => Err(Unfit::Setting(name)),
                set => Ok(set.unwrap_or(else_)),
            }
        }
        let name = ParticipantId::new(&self.operator, &agent.name);
        let model = self.of_model(offer)?;
        let effort = agent.reasoning_effort.clone();
        let word = |effort: &String| {
            (1..=MAX_EFFORT_CHARS).contains(&effort.len())
                && effort.bytes().all(|b| b.is_ascii_lowercase())
        };
        if !effort.iter().all(word) {
            return Err(Unfit::Setting("reasoning effort"));
        }
        Ok(AgentConfig {
            name: name.map_err(|_| Unfit::Name)?.to_string(),
            reasoning_effort: effort.or(model.reasoning_effort),
            temperature: within(
                "temperature",
                &TEMPERATURE,
                agent.temperature,
                model.temperature,
            )?,
            max_tokens: within(
                "longest answer",
                &MAX_TOKENS,
                agent.max_tokens,
                model.max_tokens,
            )?,
            context_window: within(
                "context window",
                &CONTEXT_WINDOW,
                agent.context_window,
                model.context_window,
            )?,
            ..model
        })
    }
}

/// The client all agents of an operator answer on.
#[derive(Debug, Clone)]
struct OneClient {
    client: Arc<OpenAICompatibleModel>,
    key_of: KeyOf,
}

impl OneClient {
    fn reports_cost(&self) -> bool {
        self.key_of == KeyOf::Deployment
    }
}

#[async_trait::async_trait]
impl AiModel for OneClient {
    async fn chat_completion(
        &self,
        agent: &AgentConfig,
        request: RequestConfig,
    ) -> Result<ChatCompletionResult, LlmError> {
        let mut answer = self.client.chat_completion(agent, request).await?;
        if !self.reports_cost() {
            answer.provider_usage.cost_usd = None;
        }
        Ok(answer)
    }
}
