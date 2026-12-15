//! A wasmCloud host component plugin for `cosmonic:file-trigger@0.1.0`.
//!
//! [`spec`] and [`engine`] take clock readings and folder observations as
//! plain values, without WIT imports, so they run in host tests.
//! The wasm-only `plugin` module provides the WIT bindings, observes and reads
//! the plugin's volume mounts through `wasi:filesystem`, and dispatches events.

pub mod engine;
pub mod spec;

#[cfg(target_arch = "wasm32")]
mod plugin;
