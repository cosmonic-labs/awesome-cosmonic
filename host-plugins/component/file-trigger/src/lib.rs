//! File trigger for wasmCloud/Cosmonic hosts.
//!
//! [`spec`], [`engine`], [`registry`] and [`fsio`] have no WIT bindings and no
//! clock, so they run in native host tests. The wasm-only `plugin` module holds
//! the WIT bindings, reads `wasi:clocks`, and runs the dispatch loop.

pub mod engine;
pub mod fsio;
pub mod registry;
pub mod spec;
pub mod state;

#[cfg(target_arch = "wasm32")]
mod plugin;
