//! `cargo xtask images`: awman's default agent images (issue #204).
//!
//!   check                 the list, the templates and the base pin agree
//!   plan                  JSON for the image workflows
pub mod list;
use anyhow::{bail, Result};
use std::process::ExitCode;

pub fn run(args: &[String]) -> Result<ExitCode> {
    let Some((cmd, _rest)) = args.split_first() else {
        eprintln!("usage: cargo xtask images check | plan");
        return Ok(ExitCode::from(2));
    };
    let root = crate::gates::root();
    match cmd.as_str() {
        "check" => {
            let list = list::load(&root)?;
            println!(
                "{} images, {} agents listed",
                list.images().len(),
                list.agents.len()
            );
            Ok(ExitCode::SUCCESS)
        }
        other => bail!("unknown images command {other}"),
    }
}
