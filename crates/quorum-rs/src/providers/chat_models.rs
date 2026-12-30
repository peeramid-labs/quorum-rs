//! Which of a provider's models answer a chat, by what they take in and give
//! out. The provider's list states it, and a file of models
//! ([`KnownModels`]) sets a line right that the list has wrong or lacks.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;

use super::{Modalities, ModelOffer};

const TEXT: &str = "text";

impl ModelOffer {
    /// Whether a chat is what the model is for: text in, and text alone out.
    pub fn answers_chat(&self) -> bool {
        self.answers_chat_with(&[])
    }

    /// Whether the model answers a chat when its text may come with `kinds`,
    /// such as `image`. A model of which nothing is known does; one whose
    /// calls are stated without a chat among them does not.
    pub fn answers_chat_with(&self, kinds: &[&str]) -> bool {
        let text = |side: &[String]| side.is_empty() || side.iter().any(|kind| kind == TEXT);
        let fits = self.modalities.as_ref().is_none_or(|known| {
            let wanted = |kind: &String| kind == TEXT || kinds.contains(&kind.as_str());
            text(&known.input) && text(&known.output) && known.output.iter().all(wanted)
        });
        fits && self.takes_chat != Some(false)
    }
}

/// What models take in and give out, by name, as a user of the SDK states it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(try_from = "serde_yaml::Mapping")]
pub struct KnownModels(BTreeMap<String, Modalities>);

impl TryFrom<serde_yaml::Mapping> for KnownModels {
    type Error = String;

    fn try_from(lines: serde_yaml::Mapping) -> Result<Self, String> {
        let read = |(name, stated): (serde_yaml::Value, serde_yaml::Value)| {
            let name = name.as_str().unwrap_or_default();
            let known = stated.as_str().and_then(Modalities::read);
            match known.filter(|_| !name.is_empty() && name == plain(name)) {
                Some(known) => Ok((name.to_string(), known)),
                None => Err(format!(
                    "the model `{name}` needs a line such as `text+image->text`, and a name in \
                     small letters without what follows a `:` or an `@`"
                )),
            }
        };
        lines
            .into_iter()
            .map(read)
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

impl std::str::FromStr for KnownModels {
    type Err = serde_yaml::Error;

    fn from_str(yaml: &str) -> Result<Self, Self::Err> {
        serde_yaml::from_str(yaml)
    }
}

static SHIPPED: LazyLock<KnownModels> = LazyLock::new(|| {
    serde_yaml::from_str(include_str!("chat_models/shipped.yml"))
        // slop:allow rust_non_test_unwrap: the file is built in, and a test reads it
        .expect("the shipped models are valid lines")
});

impl KnownModels {
    /// The example the SDK ships, read from `chat_models/shipped.yml`.
    pub fn shipped() -> &'static Self {
        &SHIPPED
    }

    /// These models with `own` added; one of the same name is replaced.
    pub fn with(mut self, own: Self) -> Self {
        self.0.extend(own.0);
        self
    }

    /// The model `id` of a provider: the line of its whole id, else the line
    /// of what follows the last `/`.
    pub fn get(&self, id: &str) -> Option<&Modalities> {
        let id = plain(id);
        let name = id.rsplit('/').next()?;
        self.0.get(&id).or_else(|| self.0.get(name))
    }

    /// `offers` with what is known here in the place of what their provider
    /// stated.
    pub fn correct(&self, mut offers: Vec<ModelOffer>) -> Vec<ModelOffer> {
        for offer in &mut offers {
            if let Some(known) = self.get(&offer.id) {
                offer.modalities = Some(known.clone());
            }
        }
        offers
    }
}

/// `id` in small letters without its variant or region: `a/b:free` and
/// `a/b@eu` are `a/b`.
fn plain(id: &str) -> String {
    let end = id.find([':', '@']).unwrap_or(id.len());
    id[..end].trim().to_lowercase()
}
