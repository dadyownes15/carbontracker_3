//! [Sources]: every provider a tracker reads, and what each of their sources
//! measures. A provider registry creates it; [start](crate::start) runs on it.

use std::collections::HashMap;
use std::time::Duration;

use crate::config::{ConfigError, FetchPolicy};
use crate::domain::source::{SourceCatalog, SourceDescription, SourceKind};
use crate::domain::{Cooldown, ProviderId, SourceId};
use crate::ports::outbound::Provider;
use crate::state::{Role, SamplerConfig};

/// [Sources::split]: the providers, how each is read, and the catalog.
pub(crate) type Split = (HashMap<ProviderId, Box<dyn Provider>>, HashMap<ProviderId, SamplerConfig>, SourceCatalog);

/// Every provider a tracker reads, and what each of their sources measures.
///
/// Checked as it is built. A source's role follows from its description: the
/// one [Intensity](SourceDescription::Intensity) source is the grid
/// emissions are counted against.
#[derive(Default)]
pub struct Sources {
    providers: HashMap<ProviderId, Box<dyn Provider>>,
    descriptions: HashMap<SourceId, SourceDescription>,
    intensity: Option<SourceId>,
}

/// Why [Sources] refused a provider.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourcesError {
    #[error("provider {0:?} was already added")]
    DuplicateProvider(ProviderId),
    #[error("source {0} was already added")]
    DuplicateSource(SourceId),
    #[error("source {id} does not belong to provider {provider:?}")]
    ForeignSource { id: SourceId, provider: ProviderId },
    #[error("source {0} would be a second grid intensity; emissions are counted against one")]
    SecondIntensity(SourceId),
    #[error("provider {0:?} serves both power and intensity sources; a provider serves one kind")]
    MixedKinds(ProviderId),
}

impl Sources {
    /// No providers yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add `reader` under `provider`, serving `sources`. Nothing is added if
    /// any of it is refused.
    ///
    /// # Errors
    ///
    /// [SourcesError] if `provider` or a source was already added, a source
    /// names another provider, the sources are not all of one kind, or a
    /// source would be a second intensity.
    pub fn add_provider(
        &mut self,
        provider: ProviderId,
        reader: impl Provider,
        sources: impl IntoIterator<Item = (SourceId, SourceDescription)>,
    ) -> Result<(), SourcesError> {
        if self.providers.contains_key(&provider) {
            return Err(SourcesError::DuplicateProvider(provider));
        }
        let sources: Vec<(SourceId, SourceDescription)> = sources.into_iter().collect();
        if sources.windows(2).any(|pair| pair[0].1.kind() != pair[1].1.kind()) {
            return Err(SourcesError::MixedKinds(provider));
        }

        let mut intensity = self.intensity;
        for (index, (source, description)) in sources.iter().enumerate() {
            if source.provider() != provider {
                return Err(SourcesError::ForeignSource {
                    id: *source,
                    provider,
                });
            }
            if self.descriptions.contains_key(source)
                || sources[..index].iter().any(|(seen, _)| seen == source)
            {
                return Err(SourcesError::DuplicateSource(*source));
            }
            match description.kind() {
                SourceKind::Intensity if intensity.is_some() => {
                    return Err(SourcesError::SecondIntensity(*source));
                }
                SourceKind::Intensity => intensity = Some(*source),
                SourceKind::Power => {}
            }
        }

        self.providers.insert(provider, Box::new(reader));
        self.descriptions.extend(sources);
        self.intensity = intensity;
        Ok(())
    }

    /// Split into the providers, how each is read under `fetch` with the
    /// watchdog at `readout_interval`, and the [SourceCatalog] that
    /// describes the sources. Asks each provider its cooldown.
    ///
    /// # Errors
    ///
    /// [ConfigError::UnknownProvider] if `fetch` names a provider these
    /// sources do not have.
    pub(crate) fn split(
        self,
        fetch: &FetchPolicy,
        readout_interval: Duration,
    ) -> Result<Split, ConfigError> {
        if let Some(&unknown) = fetch.providers.keys().find(|id| !self.providers.contains_key(id)) {
            return Err(ConfigError::UnknownProvider(unknown));
        }
        let mut by_provider: HashMap<ProviderId, Vec<SourceId>> = HashMap::new();
        for &source in self.descriptions.keys() {
            by_provider.entry(source.provider()).or_default().push(source);
        }
        let samplers = self
            .providers
            .iter()
            .map(|(&id, provider)| {
                let mut serves = by_provider.remove(&id).unwrap_or_default();
                serves.sort();
                // A provider serves one kind: power waits, the intensity holds.
                let role = if serves.iter().any(|source| self.descriptions[source].kind() == SourceKind::Intensity) {
                    Role::Intensity
                } else {
                    Role::Power
                };
                let cooldown = provider.cooldown();
                let watchdog = match cooldown {
                    Cooldown::After(cooldown) => readout_interval.max(cooldown),
                    Cooldown::Never => readout_interval,
                };
                (id, SamplerConfig { role, cooldown, timeout: fetch.timeout, watchdog, serves })
            })
            .collect();
        let catalog = SourceCatalog::pairing_all(self.descriptions, self.intensity);
        Ok((self.providers, samplers, catalog))
    }
}
