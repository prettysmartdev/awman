//! Work item sources (WI 0147): resolving `--work-item` references, staging
//! execution input, and editing remote work items through a synced draft.

pub mod draft_sync;
pub mod edit;
pub mod input;
pub mod resolver;
pub mod spec_service;

pub use input::{
    frozen_work_item_context, prepare_frozen_work_item_input, prepare_work_item_input,
    restore_work_item_input, PreparedWorkItemInput,
};
pub use resolver::{
    canonical_source_id, find_work_item_file, is_local_reference, is_valid_work_item_key,
    local_path_work_item_key, local_work_item_key, parse_work_item_number,
    refuse_ambiguous_work_item, remote_work_item_key, review_discovered_work_item, CandidateRow,
    FrozenWorkItem, ResolvedWorkItem, SourceOutcome, WorkItemCandidate, WorkItemCreationTarget,
    WorkItemDiscovery, WorkItemError, WorkItemOrigin, WorkItemResolver, WorkItemSourceDesc,
};
