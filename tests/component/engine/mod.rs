//! Component tests: Layer 1 engines and transports (owner: slice-layer1-engine).
//!
//! Every test builds its sandbox with `crate::support::sandbox("engine::<module>::<test>")`.
//! `conformance` runs `awman::engine::conformance` (the shared runtime suite) against the
//! verified fakes modelled in `fake_world`; the boundary tier runs the same suite against
//! the real implementations.

mod acp;
mod agent;
mod agent_runtime;
mod auth;
mod conformance;
pub(crate) mod container;
mod container_stop;
mod credential_refresh;
mod credentials;
mod docker_network;
mod fake_world;
mod git;
mod git_credentials;
mod git_credentials_windows;
#[cfg(unix)]
mod git_host_config;
mod git_observation;
mod git_push_retry;
mod git_transport;
mod host_cli;
#[cfg(unix)]
mod host_settings;
mod image_prep;
mod issue;
mod leftovers;
mod live_commits;
mod merges;
mod nested_commits;
mod nested_repositories;
mod network;
mod oci;
mod oci_doubles;
mod overlay;
mod parity_engine;
mod process;
mod ready;
mod regressions;
mod remote;
mod remote_push_index;
mod snapshot;
mod sparse_commits;
mod terminal;
mod workflow;

mod project;
