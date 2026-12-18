//! The contract between the run and an estimator: what it takes ([Inputs]),
//! who it is ([EstimatorId]) and what it gives ([EnergyEstimate]).
//!
//! An estimator turns what a call at an external source reports, such as
//! tokens, into the energy it used there. It never touches intensity: the
//! source prices the energy. It is pure: the same label, inputs and version
//! give the same estimate, so a record can be estimated again later.

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt;

/// An estimator's name and version, as a record names it: `llm-tokens@2026.11`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EstimatorId {
    pub name: String,
    pub version: String,
}

impl fmt::Display for EstimatorId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}@{}", self.name, self.version)
    }
}

/// Something an estimator takes. The run records its type and fields and
/// hands it to the estimator; it never reads it. Each concrete type lives
/// with the estimators that take it.
pub trait Inputs: Send + Sync + fmt::Debug {
    /// Its type's name, as the record writes it: `tokens`.
    fn input_type(&self) -> &'static str;
    /// Its fields, as the record writes them.
    fn fields(&self) -> BTreeMap<&'static str, f64>;
    /// For an estimator to read its own type back.
    fn as_any(&self) -> &dyn Any;
}

/// What an estimator makes of one call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EnergyEstimate {
    /// The energy used, with a low and high bound when the estimator has them.
    Energy { kwh: f64, range: Option<(f64, f64)> },
    /// The estimator does not cover this label.
    Unknown,
}

/// Turns inputs of one type into energy.
pub trait Estimator: Send + Sync {
    fn id(&self) -> &EstimatorId;
    /// The [Inputs::input_type] it takes; the run refuses any other.
    fn input_type(&self) -> &'static str;
    /// Pure: same label, inputs and version give the same estimate. Only
    /// called with inputs of [Estimator::input_type].
    fn estimate(&self, label: &str, inputs: &dyn Inputs) -> EnergyEstimate;
}
