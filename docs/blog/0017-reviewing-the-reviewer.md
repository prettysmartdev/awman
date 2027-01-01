# awman 0.16: when a pull request changes its own reviewer

I want a second opinion on a pull request. How much of that second opinion should the pull request itself get to configure?

---

```sh
# install or upgrade
curl -s https://prettysmart.dev/install/awman.sh | sh
```

---

## The missing migration

Say I have a project that generates a few thousand lines of SQL every time I change the schema. I get tired of telling my code agent to skip the generated files, so I give it a little tool that lists the files worth reviewing. I check that tool into the repo so everyone can use it.

A few weeks later we start generating SQL in a second directory. Somebody updates the tool to cover both. The whole change to its ignore list fits on one line.

```diff
- generated/*.sql
+ **/*.sql
```

That takes care of both directories. It also takes care of `migrations/042_drop_legacy_ids.sql`, a hand-written migration in the same pull request. My reviewer never sees it on the list.

I like keeping the tools for a project in the repo. I also want to know when I'm about to run a different version of one of those tools. Both versions work perfectly well in a container.

## What did I approve?

In awman 0.16 I've added [aw](https://github.com/prettysmartdev/aw) as a built-in agent. With aw I can put together my own agent by picking a model, giving it tools and deciding what each one can access. That setup lives in a manifest called `aw.toml`.

In this project I'd put the tool and its ignore list in a local plugin. The manifest tells aw where to find the plugin. I could read `aw.toml` from top to bottom twice and still miss that change to the SQL pattern.

So when I approve a repository manifest in awman, that approval covers the files in the local plugin too. It also covers the lockfile and any local components the manifest loads. Once I've [set up aw](../03-agent-sessions.md#set-up-aw), I can review and approve that setup on `main` from my terminal.

```sh
awman ready --agent aw
```

## The copy in pull request 42

Now I want to review pull request 42. I've committed a complete `aw.lock` so aw can work with a read-only checkout, and my manifest uses Anthropic, so I pass in my key for this session.

```sh
awman chat --agent aw --pr 42 --read-only-workspace \
  --overlay 'env(ANTHROPIC_API_KEY)'
```

The read-only mount keeps the agent from editing my migration. It does nothing to help the agent find it.

Here's where `--pr 42` matters. I ran `ready` on `main`, but awman checks the plugin in the pull request's worktree, where the agent will actually run. The ignore list has changed. Even though `aw.toml` is identical, awman asks me to [review the setup again](../04-security-and-isolation.md#aw-manifests) before starting the agent.

That prompt is my cue to look at the plugin diff. I can decline the launch, point out the overly broad pattern and ask for a test that puts a migration and a generated file in the same change.

---

Once the migration is back on the list, I can ask the question I wanted a second opinion on in the first place. “If we drop those IDs today, can yesterday's version of the app still run?”

---

Source and issues at [github.com/prettysmartdev/awman](https://github.com/prettysmartdev/awman). More at [prettysmart.dev](https://prettysmart.dev). Feedback and contributions welcome.
