//! The trace router's core: config, rules, transforms, sinks, per-destination delivery, metrics,
//! and the `Router` that ties them (`pipeline`). Stateless: nothing here touches a disk.
#![forbid(unsafe_code)]

pub mod config;
pub mod cost;
pub mod delivery;
pub mod derive;
pub mod json_logs;
pub mod map;
pub mod meta;
pub mod metrics;
pub mod net;
pub mod normalize;
pub mod pii;
pub mod pipeline;
pub mod rules;
pub mod sample;
pub mod sink;
pub mod transform;

pub use config::Config;
pub use metrics::Metrics;
pub use pipeline::{Full, Refused, Router};
