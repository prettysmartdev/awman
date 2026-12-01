import { describe, expect, it } from 'vitest';
import { isEngineFrame, isInstanceSnapshot } from '@/lib/client/validate';
import { baseline, preview, projectId } from '../components/projectEditorFixtures';
import { snapshot } from '../screens/helpers';
const frame = (response: unknown) => ({ type: 'project_result', request_id: 'request', result: { status: 'ok', response } });
describe('project editor wire validation', () => {
  it('accepts the Rust-tagged baseline, preview, save and refusal shapes', () => {
    for (const response of [
      { kind: 'editor', baseline }, { kind: 'editor_preview', preview },
      { kind: 'editor_save', result: { outcome: 'saved', revision: 'r2', baseline } },
      { kind: 'editor_save', result: { outcome: 'refused', issues: [{ code: 'bad_root', field: { field: 'repo', at: 1 }, message: 'Bad root' }], baseline } },
    ]) expect(isEngineFrame(frame(response))).toBe(true);
  });
  it('rejects malformed fields before screens dereference them', () => {
    for (const response of [
      { kind: 'editor', baseline: { ...baseline, actions: { actions: [{ action: 'edit_metadata', label: 'Edit' }] } } },
      { kind: 'editor', baseline: { ...baseline, repos: [{ id: 'x' }] } },
      { kind: 'editor_preview', preview: { ...preview, affected_bindings: 'bad' } },
      { kind: 'editor_save', result: { outcome: 'refused', issues: [{ code: 'bad_root', field: { field: 'repo', at: 'one' }, message: 'Bad root' }] } },
      { kind: 'editor_save', result: { outcome: 'saved', revision: 'r2' } },
    ]) expect(isEngineFrame(frame(response))).toBe(false);
  });
  it('validates projected entry actions while accepting an older daemon without them', () => {
    const s = snapshot(); const entry = { id: projectId, name: baseline.name, abbreviation: 'PA', status: { state: 'ready' as const }, tabs: [], last_tab: null, attention: 0, setup_source: baseline.setup_source, revision: 'r1', repos: [], actions: baseline.actions };
    s.projects = { revision: 1, selected: null, sidebar_visible: true, malformed: [], entries: [entry] };
    expect(isInstanceSnapshot(s)).toBe(true);
    const old = structuredClone(s); delete old.projects!.entries[0]!.actions; expect(isInstanceSnapshot(old)).toBe(true);
    expect(isInstanceSnapshot({ ...s, projects: { ...s.projects, entries: [{ ...entry, actions: { actions: [{ action: 'edit_metadata', unavailable: 'invented', hint: '', label: '' }] } }] } })).toBe(false);
  });
});
