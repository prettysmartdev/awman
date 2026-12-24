#!/usr/bin/env bash
# WI 0180: ordinary workflow execution and presentation may not branch on Squad.
set -euo pipefail
cd "$(dirname "$0")/.."
export LC_ALL=C
work="$(mktemp -d "${TMPDIR:-/tmp}/awman-one-path.XXXXXXXX")"
trap 'rm -rf "$work"' EXIT
observed="$work/observed"
expected="$work/expected"

# Include directories, not just the files that existed when this gate was written,
# so a new helper in the workflow/presenter implementation is also checked.
shared=(
    src/command/commands/exec_workflow
    src/command/commands/dynamic_repair.rs
    src/command/commands/workflow_preflight.rs
    src/command/commands/workflow_prerequisites
    src/command/launch
    src/command/headless.rs
    src/command/commands/attach.rs
    src/command/commands/attach
    src/command/dispatch/frontend_action.rs
    src/command/dispatch/resolved.rs
    src/command/dispatch/{mod,build}.rs
    src/command/instance
    src/command/terminals/{operations,replay,policy}.rs
    src/data/{frontend_protocol,instance_snapshot}.rs
    src/data/config/flags.rs
    src/engine/workflow
    src/engine/terminal_hub
    src/frontend/tui/{app,tabs,remote_tab,frame_presenter,container_view,workflow_view,viewer,owner_views,dialog_router,key_handler,keymap,mod,render}.rs
    src/frontend/tui/{command_frontend,event_loop,program_status_emitter,mouse_handler}.rs
    src/frontend/tui/tabs
    src/frontend/tui/key_handler
    src/frontend/tui/render/{status_bar,command_box,execution_window,tab_bar}.rs
    src/frontend/tui/render/dialog
    src/frontend/tui/dialogs/mod.rs
)

# Match case-insensitively, including embedded identifiers (e.g. is_squad,
# SharedSquadAttach) and string paths. Exempt comments only; even an existing
# import cannot be used in a new branch without adding another reviewed line.
# shellcheck disable=SC2016 # awk, not the shell, expands $0.
find "${shared[@]}" -type f -name '*.rs' -print0 |
    xargs -0 awk '
        FILENAME ~ /\/instance\/(squad_tab_set|remote_contracts|remote_harness)\.rs$/ { next }
        FILENAME ~ /\/(per_command|key_handler|render\/dialog)\/squad\.rs$/ { next }
        FILENAME ~ /\/tabs\/squad_state\.rs$/ { next }
        /^[[:space:]]*\/\// { next }
        tolower($0) ~ /squad|taskgateway|taskrunresolver|taskprerequisiteplan|taskevaluator|taskstore|runverdict|runpin|is_dashboard/ {
            sub(/^[[:space:]]+/, "")
            sub(/[[:space:]]+$/, "")
            print FILENAME "|" $0
        }
    ' | sort > "$observed"

# Each allowance is one exact occurrence, identified by a Decisions for review
# entry in the first column. Repeated occurrences require repeated allowances.
awk -F '|' '/^A[0-9]+\|/ { sub(/^[^|]+\|/, ""); print }' tools/one-code-path-allowlist.txt |
    sort > "$expected"
diff -u "$expected" "$observed"

# Squad-specific source paths must be owned by the dashboard/sidebar, scheduler,
# storage, the daemon resident owner, or Squad's own commands (including tests).
find src -type f -name '*.rs' | awk 'tolower($0) ~ /squad/' > "$work/modules"
while IFS= read -r path; do
    case "$path" in
        src/engine/squad/*|src/command/commands/squad/*|src/data/fs/squad_paths/*|src/frontend/tui/render/squad/*) ;;
        src/command/instance/squad_tab_set.rs|src/command/instance/per_command/squad.rs|src/command/daemon_runtime/features/squad.rs|src/command/daemon_api/squad.rs|src/command/dispatch/catalogue/squad.rs|src/frontend/cli/per_command/squad.rs) ;;
        src/data/squad_tabs.rs|src/data/squad_task_editor.rs|src/data/config/squad.rs|src/data/fs/squad_paths.rs|src/data/fs/squad_run_paths.rs|src/data/fs/squad_verdict.rs) ;;
        src/frontend/tui/squad_project.rs|src/frontend/tui/squad_poll.rs|src/frontend/tui/tabs/squad_state.rs|src/frontend/tui/render/squad.rs|src/frontend/tui/render/dialog/squad.rs|src/frontend/tui/key_handler/squad.rs) ;;
        src/frontend/tui/dialogs/squad_task_editor.rs|src/frontend/tui/dialogs/squad_task_editor/tests.rs) ;;
        src/frontend/tui/contracts/squad_tabs.rs|src/frontend/tui/contracts/squad_follow.rs|src/frontend/tui/contracts/squad_follow/daemon_journey.rs) ;;
        *) echo "Unreviewed Squad module: $path" >&2; exit 1 ;;
    esac
done < "$work/modules"

# The former parallel implementations may never return, even under the allowed
# scheduler/command directory. The optional verdict gate must stay in the
# ordinary dynamic leader drive, with the default disabled.
for retired in src/frontend/squad src/command/commands/squad/attach.rs \
    src/command/commands/squad/attach src/command/instance/per_command/squad_attach.rs \
    src/frontend/tui/squad_attach.rs; do
    if [[ -e "$retired" ]]; then
        echo "Retired implementation: $retired" >&2
        exit 1
    fi
done
grep -Fq 'leader_verdict_gate: Option<LeaderVerdictGate>' src/command/commands/exec_workflow/mod.rs
grep -Fq 'leader_verdict_gate: None' src/command/commands/exec_workflow/mod.rs
awk '
    /^    (async )?fn / { drive = 0 }
    /^    async fn drive_leader_to_workflow\(/ { drive = 1 }
    drive && /gate\.evaluate\(/ { found = 1 }
    /\.drive_leader_to_workflow\(/ { callers++ }
    END { exit !(found && callers == 2) }
' src/command/commands/exec_workflow/dynamic.rs
grep -Fq '.with_leader_verdict_gate(' src/command/commands/squad/evaluation.rs
find src -type f -name '*.rs' -print0 | xargs -0 awk '
    /\.with_leader_verdict_gate\(/ {
        if (FILENAME != "src/command/commands/squad/evaluation.rs") {
            print "Unreviewed verdict gate caller: " FILENAME ":" FNR
            failed = 1
        }
    }
    END { exit failed }
'
if grep -E 'fn[[:space:]]+run_leader\(' src/engine/squad/launcher.rs src/command/commands/squad/evaluation.rs; then
    echo "Retired leader drive" >&2
    exit 1
fi
# Both tab admissions construct the concrete frontend in prepare_run. The
# resident may set policy/logging on that frontend before passing it to the
# command, but must never substitute another implementation.
grep -Fq 'frontend: InstanceCommandFrontend,' src/command/instance/mod.rs
grep -Fq 'let frontend = InstanceCommandFrontend::new(' src/command/instance/mod.rs
grep -Fq 'self.prepare_run(session_id, parsed.clone(), feeds, pty_size, None)?' src/command/instance/mod.rs
grep -Fq 'self.prepare_run(id, parsed, feeds, size, Some(owner))?' src/command/instance/mod.rs
grep -Fq 'Ok(Box::new(prepared.frontend))' src/command/instance/squad_tab_set.rs
echo "one-code-path: OK"
