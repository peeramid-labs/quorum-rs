//! Fills the provider entries that name a record from the deployment's
//! records.

use std::path::Path;

use anyhow::Context;

use super::{AgentFleetConfig, ProviderEntry};
use crate::providers::records::{ProviderRecord, ProviderRecords};

/// The record an entry was filled from. Only
/// [`AgentFleetConfig::fill_from_records`] makes one, from the deployment's
/// own files: an entry is called without the guard, so no other record, such
/// as one of an address a customer typed, can stand in it.
#[derive(Debug, Clone)]
pub struct Filled(ProviderRecord);

impl AgentFleetConfig {
    /// Reads [`provider_records`](Self::provider_records), a path from the
    /// configuration's folder `dir`, and fills each entry that names a record.
    /// What the entry sets itself stays. Fails when a record is missing.
    /// [`load_config`](super::load_config) has done it.
    pub fn fill_from_records(&mut self, dir: &Path) -> anyhow::Result<()> {
        let mut records = ProviderRecords::shipped().clone();
        let mut source = "the shipped records".to_string();
        if let Some(file) = &self.provider_records {
            let path = dir.join(file);
            source = path.display().to_string();
            let read = || format!("the provider records `{source}` could not be read");
            let text = std::fs::read_to_string(&path).with_context(read)?;
            records = records.with(serde_yaml::from_str(&text).with_context(read)?);
        }
        for (id, entry) in &mut self.providers {
            let Some(name) = &entry.record else { continue };
            let record = records.get(name).with_context(|| {
                format!("provider `{id}` names the record `{name}`, which is not in {source}")
            })?;
            entry.fill(record.clone());
        }
        Ok(())
    }
}

impl ProviderEntry {
    fn fill(&mut self, mut record: ProviderRecord) {
        if self.base_url.is_empty() {
            self.base_url.clone_from(&record.base_url);
        }
        if let Some(header) = &self.key_header {
            record.key = header.clone();
        }
        self.engine = self.engine.take().or_else(|| record.engine.clone());
        self.concurrency = self.concurrency.or(record.limits.concurrency);
        self.qps = self.qps.or(record.limits.qps);
        self.filled_from = Some(Filled(record));
    }

    /// The record of this entry at `base_url`; `None` when it names none.
    pub(crate) fn record_at(&self, base_url: &str) -> Option<ProviderRecord> {
        let Filled(record) = self.filled_from.clone()?;
        Some(ProviderRecord {
            base_url: base_url.trim_end_matches('/').into(),
            ..record
        })
    }

    /// Refuses an entry whose record was not read, or that sets `key_header`
    /// without one: its key would go out in another way than it says.
    pub(crate) fn check_record(&self, id: &str) -> anyhow::Result<()> {
        if self.filled_from.is_none() && (self.record.is_some() || self.key_header.is_some()) {
            anyhow::bail!(
                "provider `{id}` states how it is reached, and no record was read for it: \
                 `key_header` needs a `record`, and a fleet not read by `load_config` needs \
                 `fill_from_records`"
            );
        }
        Ok(())
    }
}
