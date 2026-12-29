//! One function per phase of design 3.1; `run.rs` decides which to run.
pub(super) mod hosted;
pub(super) mod images;
pub(super) mod late;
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
        // A rehearsal has no confirmation, so it exercises the tag job here.
        "seal" => seal::seal(ctx, span).and_then(|()| {
            if ctx.j.rehearsal {
                images::check_tagging(ctx, phase, span)
            } else {
                Ok(())
            }
        }),
        "confirm" => {
            images::check_tagging(ctx, phase, span).and_then(|()| seal::confirm(ctx, span))
        }
        "land" => publish::land(ctx, span),
        "tag" => publish::tag(ctx, span).and_then(|()| images::tag(ctx, span)),
        "publish" => publish::publish(ctx, span),
        "verify" => publish::verify(ctx, span),
        "cleanup" => publish::cleanup(ctx),
        other => Err(Stop::new("state-corrupt", format!("unknown phase {other}"))),
    }
}
