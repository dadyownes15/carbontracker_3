//! A caller's estimator, written in Python, behind the run's [Estimator]
//! trait. The ledger calls it from the Python thread recording a
//! measurement, which holds the interpreter already.

use std::sync::{Arc, Mutex};

use carbontracker_run::{EnergyEstimate, Estimator, EstimatorId, Inputs, Tokens};
use pyo3::prelude::*;
use pyo3::types::PyDict;

/// An exception an estimator raised, kept for the call that recorded the
/// measurement to raise once the ledger is done.
pub type Raised = Arc<Mutex<Option<PyErr>>>;

pub struct PyEstimator {
    id: EstimatorId,
    input_type: &'static str,
    object: Py<PyAny>,
    raised: Raised,
}

impl PyEstimator {
    /// Wraps `object`, whose `name`, `version` and input type the Python side
    /// read; `input_type` is a type the run knows, such as `"tokens"`.
    pub fn new(object: Py<PyAny>, name: String, version: String, input_type: &str, raised: Raised) -> PyResult<Self> {
        let input_type = match input_type {
            Tokens::INPUT_TYPE => Tokens::INPUT_TYPE,
            other => return Err(pyo3::exceptions::PyValueError::new_err(format!("no input type named {other}"))),
        };
        Ok(Self { id: EstimatorId { name, version }, input_type, object, raised })
    }
}

impl Estimator for PyEstimator {
    fn id(&self) -> &EstimatorId {
        &self.id
    }

    fn input_type(&self) -> &'static str {
        self.input_type
    }

    fn estimate(&self, label: &str, inputs: &dyn Inputs) -> EnergyEstimate {
        Python::attach(|py| {
            let call = || -> PyResult<EnergyEstimate> {
                let fields = PyDict::new(py);
                for (name, value) in inputs.fields() {
                    fields.set_item(name, value)?;
                }
                let estimated = py.import("carbontracker.external")?.getattr("_estimate")?.call1((
                    self.object.bind(py),
                    label,
                    inputs.input_type(),
                    fields,
                ))?;
                let estimated: Option<(f64, Option<f64>, Option<f64>)> = estimated.extract()?;
                Ok(match estimated {
                    None => EnergyEstimate::Unknown,
                    Some((kwh, Some(low), Some(high))) => EnergyEstimate::Energy { kwh, range: Some((low, high)) },
                    Some((kwh, _, _)) => EnergyEstimate::Energy { kwh, range: None },
                })
            };
            call().unwrap_or_else(|error| {
                self.raised.lock().expect("not poisoned").replace(error);
                EnergyEstimate::Unknown
            })
        })
    }
}
