# Unreleased

## Work item integrations

- **Linear work items.** Use Linear issues with `--work-item`/`-w`, configure a
  team for `new spec`, or edit an issue with `edit spec`. Linear references are
  resolved explicitly or through the configured default; the receiving awman
  process needs `LINEAR_API_KEY`. Tracker credentials stay outside agent
  containers unless separately authorized. See [GitHub and Linear work items](../10-github-integration.md).
- **GitHub issue #64:** [Linear integration](https://github.com/prettysmartdev/awman/issues/64).

## Release process (maintainers)

- **Linux Docker Sandboxes release check returns.** `make release LINUX_HOST=user@host` now also requires the Docker Sandboxes smoke on that Linux host, against the exact release binary. A saved Linux host alone still serves only the KVM and Docker checks, and the choice is fixed for the release. See [Selecting the Linux release host](../11-runtimes.md#selecting-the-linux-release-host).
- **Linux problems reported earlier.** Tools, `sbx` sign-in and OCI export support are checked before anything is pushed or built, and the check recovers from interruptions and lost SSH connections only after cleanup is verified. See [builder setup](../11-runtimes.md#setting-up-the-linux-builder).
- **Large uploads.** Release assets get a 900-second transfer deadline instead of the two-minute API deadline. A timed-out or lost upload is read back and reconciled before anything is sent again.
- **Safer publication.** The release stops if the draft was moved to another tag or holds anything other than the sealed assets.

---

[Back to contents](../contents.md)
