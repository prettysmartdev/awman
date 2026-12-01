import type { ProjectActionProjection, ProjectEditorBaseline, ProjectEditorPreview } from '@/lib/client/types';
export const projectId = 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee';
export const repoId = '11111111-2222-4333-8444-555555555555';
export const actions: ProjectActionProjection = { actions: [
  { action: 'open_editor', label: 'View', hint: 'View project details.' },
  { action: 'edit_metadata', label: 'Edit', hint: 'Edit authorized metadata.' },
  { action: 'edit_config', label: 'Settings', unavailable: 'owner_only', hint: "Use the owner shell: awman project edit 'Payments' --config-set KEY=VALUE" },
  { action: 'approve', label: 'Approve', unavailable: 'owner_only', hint: "Use the owner shell: awman project approve 'Payments'" },
  { action: 'delete', label: 'Delete', unavailable: 'owner_only', hint: "Use the owner shell: awman project delete 'Payments'" },
] };
export const baseline: ProjectEditorBaseline = { project_id: projectId, revision: 'r1', name: 'Payments', project_dir: '', repos: [{ id: repoId, slug: 'api', source: '/work/api', mount_scope: 'gitRoot', guest_path: '/workspace/repos/api', is_primary: true }], primary: repoId, setup_source: 'project', config: [], actions, read_only: false };
export const preview: ProjectEditorPreview = { ok: true, baseline_revision: 'r1', issues: [], metadata_changes: [{ field: { field: 'name' }, label: 'Name', from: 'Payments', to: 'New name' }], config_changes: [], affected_bindings: [{ id: repoId, slug: 'api', source: '/work/api', mount_scope: 'gitRoot', guest_path: '/workspace/repos/api', effect: 'reauthorized' }] };
