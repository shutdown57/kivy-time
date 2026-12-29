//! The `kivy-time` server: configuration, logging, metrics and (from P8) frontends.

// The nested SSE stream types pass rustc's default depth of 128, which newer
// compilers warn about and will reject (rust-lang/rust#159228).
#![recursion_limit = "256"]

pub mod config;
pub mod db;
pub mod hooks;
pub mod http;
pub mod input;
pub mod json;
pub mod logging;
pub mod metrics;
pub mod resp;
pub mod serve;
pub mod tokens;
pub mod unix;
pub mod webhooks;

/// Internals re-exported for `benches/json.rs` only; not an API.
#[doc(hidden)]
pub mod bench_api {
    pub use crate::http::routes::{WriteBody, parse, result_json};
    pub use crate::json::{Out, hex, parse_value, value};
    pub use crate::resp::cmds::resp_write;
    pub use crate::resp::parser::W;
}
