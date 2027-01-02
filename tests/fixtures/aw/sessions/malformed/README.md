# Malformed and hostile session records

Each `<case>/sessions/<dir>/` is one state tree. Every case must be rejected by
bounded metadata validation (or, for the directory-name cases, never be
discovered as a session ID). `chosen-forged` parses; the point is that
`manifest.chosen = true` grants nothing. `host-path-manifest` parses too; the
admission of a resume refuses it, because no launch mounts that path.

Cases that cannot be stored in Git are built by the test in private state:

| Case | Build |
|---|---|
| `oversize` | `session.json` padded with JSON whitespace beyond the metadata limit |
| `symlinked-record` | `session.json` is a symbolic link to a file outside the session |
| `symlinked-session` | the session directory is a symbolic link |
| `hardlinked-record` | `session.json` has a second hard link |
| `fifo-record` | `session.json` is a FIFO (the reader must not block) |
| `symlinked-hook-state` | `hooks/gate/always-by-origin` is a symbolic link |
