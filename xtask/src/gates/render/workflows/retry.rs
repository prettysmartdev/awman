//! Re-request hosted runners for a main CI run that failed only because GitHub
//! never assigned one. The decision is `ci/rerun-unacquired.sh`, inlined so the
//! job checks out nothing and runs no step from the commit under test.
use super::pieces::{header, indent};

const SCRIPT: &str = include_str!("../../../../../ci/rerun-unacquired.sh");

pub fn render() -> String {
    let mut s = header("CI runner retry");
    s.push_str(&format!(
        r#"
# A hosted job that is never assigned a runner executes nothing, yet fails the
# gate and leaves main red until someone re-runs it. This re-runs the failed
# jobs of such a run, for pushes to main only, and never when any job ran and
# failed. The limit and the classification are in ci/rerun-unacquired.sh.
on:
  workflow_run:
    workflows: [CI]
    types: [completed]

permissions:
  contents: read

defaults:
  run:
    shell: bash

jobs:
  rerun:
    name: Re-request unacquired runners
    if: ${{{{ github.event.workflow_run.conclusion == 'failure' && github.event.workflow_run.event == 'push' && github.event.workflow_run.head_branch == 'main' }}}}
    runs-on: ubuntu-24.04
    timeout-minutes: 5
    permissions:
      actions: write
      checks: read
    steps:
      - name: Re-run the failed jobs when every one of them never got a runner
        env:
          GH_TOKEN: ${{{{ github.token }}}}
          RUN_ID: ${{{{ github.event.workflow_run.id }}}}
          RUN_ATTEMPT: ${{{{ github.event.workflow_run.run_attempt }}}}
        run: |
          {script}
"#,
        script = indent(SCRIPT, 10).trim_start()
    ));
    s
}
