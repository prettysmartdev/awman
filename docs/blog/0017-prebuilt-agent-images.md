# awman 0.16: prebuilt agent images

I got tired of watching Docker install the same tools every time I set up a new repo. I figured I could do that part once and share the result.

---

```sh
# install or upgrade
curl -s https://prettysmart.dev/install/awman.sh | sh
```

---

## Two lines of Dockerfile

Starting with 0.16, I'm publishing images for Claude Code, Codex, OpenCode 1.x and 2.x, and [aw](../03-agent-sessions.md#aw-agent-wasm), which is new to awman in this release.

To try Codex with Docker in a fresh repo, I put one line in `Dockerfile.dev`.

```dockerfile
FROM ghcr.io/prettysmartdev/awman-base:v0.16.0
```

I create the `.awman` directory and put one more line in `.awman/Dockerfile.codex`.

```dockerfile
FROM ghcr.io/prettysmartdev/awman-codex:v0.16.0
```

Now the build just pulls those images, and I can start a chat.

```sh
awman ready --agent codex --build
awman chat --agent codex
```

The images are public. You can pull them without logging in to GitHub. You still use your own Codex account.

## When I use my own image

For a little Python or Node.js project, I'd probably leave it there. Both are already installed, along with Git, ripgrep and a bunch of other tools I use every day.

For awman itself, I need Rust. So I keep my own `Dockerfile.dev` and use [awman's usual recipe](../11-runtimes.md#moving-to-your-own-image) to install Codex on top of it. If you already have a setup you like, it works just as it did before.

---

You can also pull the image [directly into a builtin microVM](../00-getting-started.md#on-the-builtin-runtime). That's how I'd try it on an Apple Silicon Mac without Docker.

---

Source and issues at [github.com/prettysmartdev/awman](https://github.com/prettysmartdev/awman). More at [prettysmart.dev](https://prettysmart.dev). Feedback and contributions welcome.
