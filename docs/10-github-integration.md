# GitHub and Linear Work Items

GitHub issues and Linear issues can both be work items through the shared
`--work-item` (`-w`) option and `workItems.source` setting. Use either source
as input to `exec prompt` or a workflow, seed a spec with `new spec`, or edit
an existing issue with `edit spec`. Configure source defaults and Linear team
access in [work item source configuration](07-configuration.md#work-item-sources).

GitHub pull request worktrees are a separate feature: `--pr` on `chat` and
`exec prompt` selects a GitHub pull request checkout. It does not select a
work item source. See [Pull requests for `--pr`](#pull-requests-for---pr).

Every command that accepts `--work-item` also accepts `-w`, including
`new spec`, `exec prompt`, `exec workflow`, and the remote execution variants.
For example, `awman exec prompt -w github:84` uses issue 84 as its prompt,
while `awman exec prompt -w linear:ENG-123` uses a Linear issue.

## Choose GitHub as the default source

Set this in the repository config to make bare numbers refer to issues in the
repository's GitHub `origin`:

```sh
awman config set workItems.source github
```

Or select GitHub explicitly for an individual command, regardless of the
configured default:

| Reference | Example |
|---|---|
| GitHub issue number | `github:84` or `#84` (uses `origin`) |
| Repository shorthand | `prettysmartdev/awman#84` |
| GitHub issue URL | `https://github.com/prettysmartdev/awman/issues/84` |

With `workItems.source = "github"`, a bare number such as `84` also selects
issue 84 on `origin`. A bare number requires `origin` to point to GitHub. For
explicit references, the owner and repository come from the reference.
Supported GitHub remotes include HTTPS, `git@github.com:...`, and
`ssh://git@github.com/...` forms. Issue URLs must be on `github.com`.

Use `github:<N>` when you want a value to clearly select GitHub even if the
repository defaults to local work item files. See
[work item source configuration](07-configuration.md#work-item-sources) for
all source values and trusted HTTP providers.

## Use an issue as input

```sh
# Run a prompt based on an issue
awman exec prompt --work-item github:84

# Add your own framing before the issue content
awman exec prompt "Review this for security issues" --work-item github:84

# Supply the issue to a workflow and its work item template variables
awman exec workflow aspec/workflows/plan.toml --work-item github:84
```

The issue title and body are made available as the work item. Workflows can
use `{{work_item_content}}`, `{{work_item_title}}`, and the other documented
[work item inputs](06-dynamic-workflows.md#work-item-inputs). Dynamic workflows
require a work item; if none is supplied, the command fails before launch.

When a workflow uses an isolated worktree, its branch is named after the issue
number and title, for example `awman/84-fix-login-timeout`, and its worktree
folder is `awman-84-fix-login-timeout`. The title becomes lowercase words, cut
at a word boundary. The prefix and separators follow your
[naming settings](07-configuration.md#branch-and-worktree-names), and an
interactive run shows the names for you to accept or edit before anything is
created; see [Branch and worktree names](05-workflows.md#branch-and-worktree-names).
Branches and worktrees created under earlier naming are not found or resumed
automatically.

## Linear work items

Choose Linear as the repository default and set the UUID of the team where
new issues should be created. Store the team UUID in repository configuration;
provide the API key separately in the environment of the awman process that
will contact Linear:

```json
{"workItems":{"source":"linear","linear":{"teamId":"<team-uuid>"}}}
```

```sh
export LINEAR_API_KEY=...
```

For a remote, daemon, or worker run, the key must be available to the
receiving server process. The client key is not forwarded. awman uses the key
for tracker requests and does not pass it to the agent container unless you
independently authorize it through an agent environment overlay.

Supported references include `linear:ENG-123`, a Linear issue UUID prefixed
with `linear:`, a bare identifier or UUID when Linear is the selected
default, and an issue URL such as `https://linear.app/acme/issue/ENG-123`. Explicit references
select Linear regardless of the default source. A bare `42` is rejected when
Linear is the default; awman does not guess a team or search another source.

Malformed HTTPS spellings are rejected before local-file lookup. Linear issue
URLs also reject traversal segments, backslashes and encoded hosts or path
separators. Title slugs, queries and fragments do not change the selected issue.

Use Linear as a prompt or workflow input just as you would a GitHub issue:

```sh
awman exec prompt -w linear:ENG-123
awman exec workflow aspec/workflows/plan.toml -w https://linear.app/acme/issue/ENG-123
```

For workflow templates, `{{work_item_number}}` expands to the Linear
identifier (`ENG-123`); `{{work_item_content}}` and `{{work_item_title}}` use
the issue description and title. Dynamic workflows can also use Linear
references and resume against the same work item.

## Create an issue with `new spec`

With `workItems.source = "github"`, `new spec` creates an issue instead of a
numbered local file. Start a new issue from the configured template:

```sh
awman new spec
```

Awman asks for the type, title and summary, then launches an agent with a
private draft. Before launch it names the destination and explains that edits
are published while the agent runs. The first meaningful edit creates the
issue; later edits update it. An unchanged draft creates nothing. Dismissing an
initial question creates nothing. Cancellation after publication does not undo
updates; review the reported issue URL if you stop before completion.

For unattended creation, use `--headless --title "..." --prompt "..."` (or
`--json`). `--kind` supplies the type and `--yolo` enables the agent's configured
most-permissive mode.

You can also seed a new spec from an existing GitHub or Linear issue by
passing its reference with `--work-item` while the configured creation target
is local or another provider. If the seed is already in the configured target,
awman refuses to duplicate it and suggests `awman edit spec <ref> --amend`
instead. If Linear reports an uncertain create outcome, awman keeps the draft
and asks you to check Linear before trying again.

<a id="edit-an-existing-issue"></a>
<a id="edit-an-existing-work-item"></a>
## Edit an existing work item

```sh
awman edit spec github:84 --amend
awman edit spec github:84 --prompt "Add an acceptance criterion for retries"
awman edit spec linear:ENG-123 --prompt "Add acceptance criteria"
awman edit spec linear:ENG-123 --amend
```

The issue's current title and raw body seed an editable draft. awman prints the
issue URL and draft path before the agent starts, then saves edits to the issue
*while the agent runs*. Because changes are saved during execution, cancelling
is not a rollback: whatever was already uploaded stays on the issue. If you stop
an edit part-way, review the reported URL and restore or close the issue as
needed. The issue always ends with the final draft: if the draft is changed back
to the original body after an intermediate save, that restore is uploaded too
when no concurrent change blocks publishing.
`--amend` asks the agent to reconcile the issue with the code that was
written. In interactive sessions, the agent asks clarifying questions as
needed. The interactive session is the interview; `--interview` is not a
supported flag. In particular,
`awman edit spec linear:ENG-123 --amend --interview` is rejected; use
`awman edit spec linear:ENG-123 --amend` to interview interactively. See
[Editing existing artifacts](03-agent-sessions.md#editing-existing-artifacts).
A failed upload keeps the draft path available for recovery, and the error
reports the agent result and the upload result separately. If another editor
changes the issue body during the session, awman pauses publishing and keeps
the draft for recovery instead of replacing the concurrent change. If a new
issue may have been created but the response is uncertain, awman retains the
draft and tells you to check Linear before retrying, so a retry does not create
a duplicate. awman retries a
failed upload after one second, then waits twice as long after each further
failure, up to five minutes; a successful upload resets the delay. If the agent
cannot be launched at all, the unedited draft is deleted.

Linear final saving respects any outstanding retry delay and makes up to three
attempts, checking for a competing edit before each update. It waits within a
60-second budget; if the wait is longer or the attempts fail, the error gives
the remaining delay and the retained draft path. An uncertain creation is
never retried automatically.

Remote edit drafts are stored under
`.awman/context/scratch/work-items/` in the repository context. You can
delete a draft file there after confirming that you no longer need it. A
successful edit removes its draft automatically. Cancellation does not roll
back changes already published while the agent ran; review the issue URL and
restore it manually if needed.

## Review issue content as untrusted input

Issue titles and bodies are written by their authors. In public repositories,
they can contain prompt injection that asks an agent to ignore your
instructions, reveal secrets, or take unrelated actions. Review the issue and
limit the credentials, overlays, tools, and repository access available to
the run. `--yolo` does not make issue content trustworthy; the same warning
applies when running without approval prompts.

## Authentication

Authenticate the GitHub CLI:

```sh
gh auth login
```

Or set `GITHUB_TOKEN` in the environment. A fine-grained personal access token
needs read access to **Issues** for fetching and write access to create or
update issues. awman never prints the token.

Issue fetches use the GitHub CLI when available and authenticated, with the
GitHub REST API as a fallback. Private repositories require authentication;
public repositories can be fetched without a token subject to GitHub's
unauthenticated rate limits.

### Tokens for workflow pull requests and CI

Fetching issues and authenticating workflow teardown steps are separate. You
do not need `env(GITHUB_TOKEN)` or `ssh()` overlays for `push_branch`,
`create_pull_request` or `poll_ci`: before a workflow starts, awman checks the
remote and offers a credential source when a step needs one — a host variable
(`GH_TOKEN` or `GITHUB_TOKEN` by default), `gh auth token`, a pasted token, or
the configured `workflows.prerequisites.githubToken.acquire.argv` command. If
you decline, the workflow stops by default; `--prerequisite-unresolved warn`
lets it continue with a warning.

A granted token goes only to the step that needs it: an HTTPS `push_branch`
gets Git push authentication and `create_pull_request` gets `GH_TOKEN` for
`gh`. `poll_ci` uses an authenticated host `gh` when available, otherwise the
granted token. Tokens are redacted from workflow output and never written to
the remembered-decision file. The agent image still needs `gh` installed for
`create_pull_request`.

For GitHub Enterprise, a token is consented for the remote's exact host.
Interactive acquisition runs `gh auth token --hostname HOST` and verifies
against `https://HOST/api/v3/user`. Unattended Enterprise runs need an explicit
`--prerequisite-token env:NAME` or a remembered decision for that host; a
github.com token policy never sends a token to another host.

See [Workflow prerequisite checks](05-workflows.md#workflow-prerequisite-checks)
for the full flow.

## Pull requests for `--pr`

`awman chat --pr <ref>` and `awman exec prompt --pr <ref>` run the session in a
worktree for a GitHub pull request. See
[Agent Sessions](03-agent-sessions.md#--branch---pr-and---worktree) for the
worktree behavior.

### Accepted formats

| Form | Example |
|---|---|
| PR number | `--pr 482` |
| github.com URL | `--pr https://github.com/acme/widgets/pull/482` |
| `owner/repo#N` | `--pr acme/widgets#482` |

A bare number uses your `origin` remote, which must be on github.com. For the
other two forms, the pull request's repository must match one of your
repository's configured remotes (`origin` is preferred if several match); a
pull request from an unrelated repository is refused. Only
`https://github.com/` pull request URLs are accepted: issue URLs, `http://`,
other hosts, and URLs with queries or fragments are rejected.

### How the pull request is looked up

Like issues, the lookup runs on the host. awman first runs `gh pr view` against
`github.com` explicitly (a `GH_HOST` pointing at a GitHub Enterprise server is
not used for these lookups) and, if `gh` is missing or fails, falls back to
the GitHub REST API. Authenticate once with `gh auth login`, or export
`GITHUB_TOKEN`. Without a token, public repositories still work (at GitHub's
unauthenticated rate limit); private repositories need authentication. A
missing or unauthorized pull request fails with a hint to run `gh auth login`
or set `GITHUB_TOKEN`.

### Fork and deleted-branch pull requests

- **Same repository.** The worktree uses the PR's head branch exactly as it is
  named on GitHub, so pushes from the session update the PR. The name is
  shown for review but is not editable, and awman adds no prefix to it.
- **From a fork, or head branch deleted.** awman suggests a local branch built
  from the number and title, for example `awman/pr-482-fix-login-timeout` (your
  [naming prefix](07-configuration.md#branch-and-worktree-names) applies), in
  the folder `awman-pr-482-fix-login-timeout`, created from GitHub's pull ref.
  You can edit both names in the review before the pull ref is fetched, and a
  name that is already taken gets a numeric suffix. It does not track the fork's
  branch, so pushing to `origin` will not update the pull request. awman warns
  about this; to push to the fork, add the fork as a remote and push there
  yourself.
- **Closed or merged.** awman warns and continues with the PR's code.

Pull request worktrees are kept after the session. A same-repository pull request
is checked out in a folder named after its head branch, with `/` replaced by your part separator (`-` by default)
(`feature/login` becomes `feature-login`); awman prints the path and branch when
it starts and again when the session ends. Reopen one with `--worktree <folder>`
using that name or the full path, or with `--branch <head-branch>`. Pull request
worktrees created by earlier versions (`pr-<N>`) are not found automatically;
open them with `--worktree pr-<N>` or by path.

---

[← API & Remote Mode](09-api-and-remote-mode.md) · [Next: Runtimes →](11-runtimes.md)
