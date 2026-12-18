//! The candidates, by what they serve:
//!
//! - [power]: what devices draw;
//! - [intensity]: the grid's intensity and forecast;
//! - [system]: this host, where it is, and the config file;
//! - [estimators]: input types, and the estimators that take them.

pub(crate) mod constant;
pub(crate) mod estimators;
pub(crate) mod http;
pub(crate) mod intensity;
pub(crate) mod power;
pub(crate) mod system;
