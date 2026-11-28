//! Native kits share an asset's hosted build and are independently checkpointed.
use super::pieces::{ATTEST, UPLOAD};
use crate::manifest::Manifest;
use anyhow::Result;
pub fn render(m: &Manifest) -> Result<String> {
    let mut extra = String::new();
    for (id, n) in &m.release.native {
        if !n.required {
            continue;
        }
        // The original workflow preserves its primary (offline boot) kit path.
        let primary = m
            .release
            .native
            .iter()
            .find(|(_, other)| other.required && other.asset == n.asset)
            .map(|(id, _)| id);
        if primary == Some(id) {
            continue;
        }
        let step = id.replace(['.', '-'], "_");
        extra.push_str(&format!(r#"      - name: Checkpoint availability for {id}
        id: {step}
        if: ${{{{ inputs.asset == '{asset}' }}}}
        env:
          GH_TOKEN: ${{{{ github.token }}}}
        run: |
          artifacts=$(gh api "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/artifacts")
          expired=$(printf '%s' "$artifacts" | jq --arg name "native-kit-{id}" '[.artifacts[] | select(.name == $name and .expired == true)] | length')
          count=$(printf '%s' "$artifacts" | jq --arg name "native-kit-{id}" '[.artifacts[] | select(.name == $name and .expired == false)] | length')
          [ "$expired" -eq 0 ] && [ "$count" -le 1 ] || {{ echo 'expired or ambiguous native kit checkpoint' >&2; exit 1; }}
          echo "reuse=$([ "$count" -eq 1 ] && echo true || echo false)" >> "$GITHUB_OUTPUT"
      - name: Test-runner install for {id}
        if: ${{{{ inputs.asset == '{asset}' && steps.{step}.outputs.reuse != 'true' }}}}
        run: |
          mkdir -p out
          cargo run --locked --quiet -p xtask --target-dir "$XTASK_TARGET" -- test install-runner
      - name: Native test kit {id}
        if: ${{{{ inputs.asset == '{asset}' && steps.{step}.outputs.reuse != 'true' }}}}
        run: |
          cargo run --locked --quiet -p xtask --target-dir "$XTASK_TARGET" -- test kit --native '{id}' --commit "$COMMIT" --out "$RUNNER_TEMP/kit-{id}"
      - name: Pack native kit {id}
        if: ${{{{ inputs.asset == '{asset}' && steps.{step}.outputs.reuse != 'true' }}}}
        run: |
          cargo run --locked --quiet -p xtask --target-dir "$XTASK_TARGET" -- release kit-pack --dir "$RUNNER_TEMP/kit-{id}" --out 'out/native-kit-{id}.tar'
      - name: Attest native kit {id}
        if: ${{{{ inputs.asset == '{asset}' && steps.{step}.outputs.reuse != 'true' }}}}
        uses: {ATTEST}
        with:
          subject-path: out/native-kit-{id}.tar
      - name: Checkpoint native kit {id}
        if: ${{{{ inputs.asset == '{asset}' && steps.{step}.outputs.reuse != 'true' }}}}
        uses: {UPLOAD}
        with:
          name: native-kit-{id}
          path: out/native-kit-{id}.tar
          if-no-files-found: error
          retention-days: 90
"#, asset=n.asset));
    }
    let mut text = include_str!("release.yml").replace("@@EXTRA_NATIVE@@", &extra);
    // Keep the template's production/validation contract intact. Expose the
    // existing kit commands as API-visible steps, with the same condition,
    // environment, ordering and arguments. No compile timing artifact or cache.
    let condition = "${{ steps.checkpoint.outputs.reuse_kit != 'true' && steps.checkpoint.outputs.native != '' }}";
    let env = "        env:\n          NATIVE: ${{ steps.checkpoint.outputs.native }}\n";
    let triple = "triple=$(jq -r --arg asset \"$ASSET\" '.assets[] | select(.asset == $asset) | .triple' \"$RUNNER_TEMP/plan.json\")";
    let steps = [
        ("Native kit payload fetch", format!("{triple}\n          bash tools/msb-payloads/fetch.sh \"$triple\"")),
        ("Native kit payload verify", format!("{triple}\n          bash tools/msb-payloads/verify.sh \"$triple\"")),
        ("Native kit test-runner install", "mkdir -p out\n          cargo run --locked --quiet -p xtask --target-dir \"$XTASK_TARGET\" -- test install-runner".into()),
        ("Native test kit (selected artifact target only)", "cargo run --locked --quiet -p xtask --target-dir \"$XTASK_TARGET\" -- test kit --native \"$NATIVE\" --commit \"$COMMIT\" --out \"$RUNNER_TEMP/kit\"".into()),
        ("Native kit pack", "cargo run --locked --quiet -p xtask --target-dir \"$XTASK_TARGET\" -- release kit-pack --dir \"$RUNNER_TEMP/kit\" --out \"out/native-kit-$NATIVE.tar\"".into()),
    ];
    let replacement = steps.into_iter().map(|(name, script)| format!("      - name: {name}\n        if: {condition}\n{env}        run: |\n          {script}\n")).collect::<String>();
    let start = text
        .find("      - name: Native test kit (selected artifact target only)\n")
        .ok_or_else(|| anyhow::anyhow!("primary kit template missing"))?;
    let end = start
        + text[start..]
            .find("      - name: Attest the shipping bytes\n")
            .ok_or_else(|| anyhow::anyhow!("primary kit template boundary missing"))?;
    text.replace_range(start..end, &replacement);
    // The validator installs the runner before the smoke, as before. Keep
    // plan generation before installation and the exact smoke command intact.
    let before = text.clone();
    text = text.replace("      - name: Exact-asset smoke, entrypoints and access-reduction suites\n        run: |\n          cargo run --locked --quiet -p xtask --target-dir \"$RUNNER_TEMP/xtask-target\" -- gates release-plan > \"$RUNNER_TEMP/plan.json\"\n          cargo run --locked --quiet -p xtask --target-dir \"$RUNNER_TEMP/xtask-target\" -- test install-runner\n",
        "      - name: Validation test-runner install\n        run: |\n          cargo run --locked --quiet -p xtask --target-dir \"$RUNNER_TEMP/xtask-target\" -- gates release-plan > \"$RUNNER_TEMP/plan.json\"\n          cargo run --locked --quiet -p xtask --target-dir \"$RUNNER_TEMP/xtask-target\" -- test install-runner\n      - name: Exact-asset smoke, entrypoints and access-reduction suites\n        run: |\n");
    // A drifted template must fail rendering, not silently drop the step
    // every timing sample needs for the validate.install-runner role.
    anyhow::ensure!(text != before, "validator install-runner template missing");
    Ok(text)
}
