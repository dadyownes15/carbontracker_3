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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Fidelity, GridLocation, IntensityUnit, PowerDomain, PowerScope, ProviderError, SampleKind};
    use crate::ports::outbound::ProviderResponse;

    /// A provider that is never read here, with a cooldown.
    struct Cooling(Cooldown);

    impl Provider for Cooling {
        fn read(&mut self) -> Result<ProviderResponse, ProviderError> {
            Ok(ProviderResponse::new())
        }

        fn cooldown(&self) -> Cooldown {
            self.0
        }
    }

    fn power() -> SourceDescription {
        SourceDescription::Power {
            device_name: "cpu".to_owned(),
            domain: PowerDomain::Cpu,
            scope: PowerScope::DeviceTotal,
            sample_kind: SampleKind::Instant,
            fidelity: Fidelity::Stated,
        }
    }

    fn grid() -> SourceDescription {
        SourceDescription::Intensity {
            location: Some(GridLocation::Global),
            fidelity: Fidelity::Stated,
            unit: IntensityUnit::GramsCo2eq,
        }
    }

    /// AC/ENG-45, AC/MEAS-61, AC/MEAS-65, AC/MEAS-67: each provider's watchdog
    /// is `max(readout_interval, cooldown)`, the readout interval for a
    /// `Never` one; an intensity provider holds, every other waits.
    #[test]
    fn split_sets_each_providers_watchdog_and_role() {
        let interval = Duration::from_secs(10);
        let providers = [
            (ProviderId(1), Cooldown::After(Duration::from_millis(100)), power()),
            (ProviderId(2), Cooldown::After(Duration::from_secs(30)), power()),
            (ProviderId(3), Cooldown::Never, power()),
            (ProviderId(4), Cooldown::After(Duration::from_secs(300)), grid()),
        ];
        let mut sources = Sources::new();
        for (id, cooldown, description) in providers.clone() {
            // Power providers serve two sources, handed over out of order;
            // the intensity is one.
            let mut served = vec![(SourceId::new(id, 0), description.clone())];
            if description.kind() == SourceKind::Power {
                served.insert(0, (SourceId::new(id, 1), description));
            }
            sources.add_provider(id, Cooling(cooldown), served).unwrap();
        }
        let fetch = FetchPolicy { timeout: Duration::from_secs(3), ..FetchPolicy::default() };

        let (_, samplers, _) = sources.split(&fetch, interval).unwrap();
        let expected = [
            (Role::Power, interval),
            (Role::Power, Duration::from_secs(30)),
            (Role::Power, interval),
            (Role::Intensity, Duration::from_secs(300)),
        ];
        for ((id, cooldown, description), (role, watchdog)) in providers.into_iter().zip(expected) {
            let config = &samplers[&id];
            assert_eq!(config.role, role, "{id:?}");
            assert_eq!(config.watchdog, watchdog, "{id:?}");
            assert_eq!(config.cooldown, cooldown, "{id:?}");
            assert_eq!(config.timeout, fetch.timeout, "{id:?}");
            let serves = match description.kind() {
                SourceKind::Power => vec![SourceId::new(id, 0), SourceId::new(id, 1)],
                SourceKind::Intensity => vec![SourceId::new(id, 0)],
            };
            assert_eq!(config.serves, serves, "{id:?}: sorted");
        }
    }
}
