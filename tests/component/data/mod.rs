//! Component tests: Layer 0 data and configuration.
//!
//! Owner: workflow step `slice-layer0-data`.

mod agent_catalogue;
mod aw_image_pins;
mod config;
mod config_properties;
mod persistence;

mod context_store;
mod work_item_drafts;
mod work_item_files;

pub(crate) mod automation_store;
pub(crate) mod credential_updates;

mod agent_profiles;
mod index_publication;
mod private_files;
mod store_migration;

mod project;

mod release_fixtures;
mod workspace_handle_telemetry;
mod workspace_node_fixture;
