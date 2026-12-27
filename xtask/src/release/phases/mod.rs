//! One function per phase of design 3.1; `run.rs` decides which to run.
pub(super) mod hosted;
pub(super) mod images;
mod publish;
pub mod seal;

use super::error::{Step, Stop};
use super::run::Ctx;

/// `span` is the driver's timing span for this phase; seal, confirmation and
/// publication substeps are recorded under it.
pub fn run(ctx: &mut Ctx, phase: &str, span: Option<&str>) -> Step {
    match phase {
        "push" => hosted::push(ctx),
        "dispatch" => hosted::dispatch(ctx),
        "collect" => hosted::collect(ctx),
        "native" => hosted::native_phase(ctx),
        "seal" => seal::seal(ctx, span),
        "confirm" => seal::confirm(ctx, span),
        "land" => publish::land(ctx, span),
        "tag" => publish::tag(ctx, span).and_then(|()| images::tag(ctx, span)),
        "publish" => publish::publish(ctx, span),
        "verify" => publish::verify(ctx, span),
        "cleanup" => publish::cleanup(ctx),
        other => Err(Stop::new("state-corrupt", format!("unknown phase {other}"))),
    }
}
