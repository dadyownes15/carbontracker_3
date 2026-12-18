//! The estimators a run can name: those the package ships, and those a
//! caller adds for one run.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::ports::estimator::{Estimator, EstimatorId};

/// An estimator added under an id already taken.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("an estimator {0} is already registered")]
pub struct Clash(pub EstimatorId);

/// Estimators by id.
#[derive(Clone, Default)]
pub struct Estimators {
    by_id: BTreeMap<EstimatorId, Arc<dyn Estimator>>,
}

impl Estimators {
    /// Every estimator the package ships: none yet.
    pub fn shipped() -> Self {
        Self::default()
    }

    /// The estimator `name` at `version`, or its greatest version when
    /// `version` is `None`.
    pub fn get(&self, name: &str, version: Option<&str>) -> Option<Arc<dyn Estimator>> {
        self.by_id
            .iter()
            .rfind(|(id, _)| id.name == name && version.is_none_or(|version| id.version == version))
            .map(|(_, estimator)| Arc::clone(estimator))
    }

    /// Adds a caller's estimator.
    ///
    /// # Errors
    ///
    /// [Clash] when its id is already registered.
    pub fn add(&mut self, estimator: Arc<dyn Estimator>) -> Result<(), Clash> {
        let id = estimator.id().clone();
        if self.by_id.contains_key(&id) {
            return Err(Clash(id));
        }
        self.by_id.insert(id, estimator);
        Ok(())
    }

    /// Every estimator, by id: its id and the input type it takes.
    pub fn list(&self) -> Vec<(EstimatorId, &'static str)> {
        self.by_id.iter().map(|(id, estimator)| (id.clone(), estimator.input_type())).collect()
    }
}

impl fmt::Debug for Estimators {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self.by_id.keys().map(ToString::to_string)).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::estimator::{EnergyEstimate, Inputs};

    struct Fixed(EstimatorId);

    impl Estimator for Fixed {
        fn id(&self) -> &EstimatorId {
            &self.0
        }
        fn input_type(&self) -> &'static str {
            "tokens"
        }
        fn estimate(&self, _: &str, _: &dyn Inputs) -> EnergyEstimate {
            EnergyEstimate::Unknown
        }
    }

    fn fixed(name: &str, version: &str) -> Arc<dyn Estimator> {
        Arc::new(Fixed(EstimatorId { name: name.into(), version: version.into() }))
    }

    // AC/EXT-10
    #[test]
    fn none_ship_yet() {
        assert!(Estimators::shipped().list().is_empty());
    }

    // AC/EXT-10
    #[test]
    fn a_name_alone_finds_its_greatest_version_and_a_version_pins_one() {
        let mut estimators = Estimators::shipped();
        estimators.add(fixed("llm", "2026.01")).unwrap();
        estimators.add(fixed("llm", "2026.11")).unwrap();
        assert_eq!(estimators.get("llm", None).unwrap().id().version, "2026.11");
        assert_eq!(estimators.get("llm", Some("2026.01")).unwrap().id().version, "2026.01");
        assert!(estimators.get("llm", Some("2025.01")).is_none());
        assert!(estimators.get("other", None).is_none());
    }

    // AC/EXT-10
    #[test]
    fn an_id_already_registered_is_refused() {
        let mut estimators = Estimators::shipped();
        estimators.add(fixed("llm", "1")).unwrap();
        let clash = estimators.add(fixed("llm", "1"));
        assert_eq!(clash, Err(Clash(EstimatorId { name: "llm".into(), version: "1".into() })));
    }
}
