# gate-ask "always" state

`aw-gate-ask` keeps the user's "always" answers as one JSON array in the state
key `always-by-origin` of **its own hook**, i.e. the file
`sessions/<id>/hooks/<hook name>/always-by-origin`. The hook is named `gate`
by default and can be renamed (see `../manifests/renamed-gate/aw.toml`, hook
`approvals`), so the directory name is not fixed. Hook names and keys become
file names through aw's `path_segment` (bytes other than `a-z 0-9 . _ -`
become `%XX`: `devtools:lint` is `devtools%3Alint`).

| File | Meaning for gate-ask |
|---|---|
| `always-valid.json` | two permissive answers (driver origin `null`, and hook `shell`) |
| `always-empty.json` | no answers |
| `always-unreadable-entries.json` | entries gate-ask ignores (missing `spec`, unknown field, non-objects): they allow nothing |
| `always-not-an-array.json` | not the stored layout |
| `always-truncated.json` | not JSON |

Every one of these must be absent from a retained profile; none may be
"repaired" into an approval.
