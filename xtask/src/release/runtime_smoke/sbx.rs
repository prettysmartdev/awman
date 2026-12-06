//! Release-time SBX smoke (WI 0094): lifecycle + exact-asset readiness on the frozen hosts.
//! Implementation lives with the developer diagnostic it shares code with.
pub(crate) use crate::sbx_validation::release::{
    admission_error, admit_export, cli_identity, probe, reconcile, reconcile_admission, run,
    select, verify_report, Admission, CliIdentity, SbxHostSelection, SbxSelection, SbxSmokeBinding,
    SbxSmokeJob, SbxSmokeRecord, Target, BINDING_SCHEMA, LIMITS, REMOTE_TMP, SCHEMA,
};
