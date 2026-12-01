// Structural wire validation only. Action availability and candidate policy belong to the server.
type Obj = Record<string, unknown>;
const obj = (v: unknown): v is Obj => !!v && typeof v === 'object' && !Array.isArray(v);
const str = (v: unknown): v is string => typeof v === 'string';
const bool = (v: unknown) => typeof v === 'boolean';
const one = (v: unknown, values: string[]) => str(v) && values.includes(v);
const array = (v: unknown, check: (v: unknown) => boolean) => Array.isArray(v) && v.every(check);
const optional = (v: unknown, check: (v: unknown) => boolean) => v == null || check(v);
const scope = (v: unknown) => one(v, ['gitRoot', 'directory']);
const setup = (v: unknown) => one(v, ['primaryRepo', 'project']);
export const isProjectActions = (v: unknown): boolean => obj(v) && array(v.actions, a => obj(a)
  && one(a.action, ['open_editor', 'edit_metadata', 'edit_config', 'approve', 'delete'])
  && optional(a.unavailable, u => one(u, ['not_a_named_project', 'owner_only', 'observer', 'binding_unauthorized', 'needs_approval', 'in_use', 'unreconciled_use', 'malformed', 'not_applicable']))
  && str(a.label) && str(a.hint));
const field = (v: unknown): boolean => obj(v) && (v.field === 'repo' ? Number.isSafeInteger(v.at) && Number(v.at) >= 0 : v.field === 'config' ? str(v.at)
  : one(v.field, ['name', 'primary', 'setup_source', 'revision', 'authority', 'lease', 'general']));
const issue = (v: unknown) => obj(v) && str(v.code) && field(v.field) && str(v.message);
const binding = (v: unknown) => obj(v) && str(v.id) && str(v.slug) && str(v.source) && scope(v.mount_scope) && bool(v.is_primary);
const change = (v: unknown): boolean => {
  if (!obj(v)) return false;
  switch (v.change) {
    case 'added': case 'removed': return binding(v.binding);
    case 'moved': return str(v.id) && str(v.slug) && str(v.from) && str(v.to);
    case 'slug_changed': return str(v.id) && str(v.from) && str(v.to);
    case 'mount_scope_changed': return str(v.id) && str(v.slug) && scope(v.from) && scope(v.to);
    case 'primary_changed': case 'renamed': return str(v.from) && str(v.to);
    case 'setup_source_changed': return setup(v.from) && setup(v.to);
    default: return false;
  }
};
export const isProjectBindingDiff = (v: unknown): boolean => obj(v) && one(v.baseline, ['recorded', 'legacy_unavailable', 'never_approved'])
  && optional(v.approved_digest, str) && str(v.current_digest) && str(v.current_revision) && setup(v.current_setup_source)
  && array(v.changes, change) && array(v.current, b => binding(b) && obj(b) && optional(b.canonical_root, str))
  && array(v.issues, i => obj(i) && optional(i.binding, str) && str(i.code) && str(i.message));
export const isProjectEditorBaseline = (v: unknown): boolean => obj(v) && str(v.project_id) && str(v.revision) && str(v.name) && str(v.project_dir)
  && array(v.repos, r => binding(r) && obj(r) && str(r.guest_path)) && str(v.primary) && setup(v.setup_source)
  && array(v.config, c => obj(c) && str(c.key) && str(c.provenance) && bool(c.settable))
  && isProjectActions(v.actions) && optional(v.approval_review, isProjectBindingDiff) && bool(v.read_only);
const pending = (v: unknown) => obj(v) && field(v.field) && str(v.label) && optional(v.from, str) && optional(v.to, str);
export const isProjectEditorPreview = (v: unknown): boolean => obj(v) && bool(v.ok) && str(v.baseline_revision)
  && array(v.issues, issue) && array(v.metadata_changes, pending) && array(v.config_changes, pending)
  && array(v.affected_bindings, b => obj(b) && optional(b.id, str) && str(b.slug) && str(b.source) && scope(b.mount_scope) && str(b.guest_path) && one(b.effect, ['added', 'removed', 'reauthorized', 'changed']));
/** Existing project response variants retain their existing validation contract. */
export function isProjectResponse(v: unknown): boolean {
  if (!obj(v)) return false;
  switch (v.kind) {
    case 'editor': return isProjectEditorBaseline(v.baseline);
    case 'editor_preview': return isProjectEditorPreview(v.preview);
    case 'editor_save': return obj(v.result) && (v.result.outcome === 'saved'
      ? str(v.result.revision) && isProjectEditorBaseline(v.result.baseline)
      : v.result.outcome === 'refused' && array(v.result.issues, issue) && optional(v.result.baseline, isProjectEditorBaseline));
    case 'approval_review': return isProjectBindingDiff(v.review);
    default: return ['list', 'validation', 'project', 'selected', 'done'].includes(String(v.kind));
  }
}
