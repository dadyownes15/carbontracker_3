//! Model calls: [Tokens], what one call reports. No token estimator ships
//! yet; one goes in this file beside the type it takes.

use std::any::Any;
use std::collections::BTreeMap;

use crate::ports::estimator::Inputs;

/// One model call: tokens by kind, and its latency when known.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub latency_s: Option<f64>,
}

impl Tokens {
    /// The type's name, as the record writes it.
    pub const INPUT_TYPE: &'static str = "tokens";
}

impl Inputs for Tokens {
    fn input_type(&self) -> &'static str {
        Self::INPUT_TYPE
    }

    #[allow(clippy::cast_precision_loss, reason = "token counts are far below 2^52")]
    fn fields(&self) -> BTreeMap<&'static str, f64> {
        let mut fields = BTreeMap::from([
            ("input", self.input as f64),
            ("output", self.output as f64),
            ("cache_write", self.cache_write as f64),
            ("cache_read", self.cache_read as f64),
        ]);
        if let Some(latency) = self.latency_s {
            fields.insert("latency_s", latency);
        }
        fields
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
