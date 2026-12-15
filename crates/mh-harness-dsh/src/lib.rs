//! The dsh-like harness: dsh 0.2.1's system prompt and tool list verbatim, its agent loop
//! (runtime-context projection, parallel tool pools, compaction, image offload), subagents,
//! plan mode, goals and skills. It talks to a model only through [`mh_core::provider::Provider`]:
//! endpoints, keys and wire formats belong to the provider.

pub mod agent;
pub mod config;
pub mod goal;
pub mod plan;
pub mod session;
pub mod skill;
pub mod subagent;
pub mod title;
pub mod tools;

pub use agent::Agent;
pub use config::Config;

#[cfg(test)]
mod dsh_p2_tests;
#[cfg(test)]
mod jobs_tests;
#[cfg(test)]
mod pwsh_tests;
