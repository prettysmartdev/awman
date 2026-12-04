// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { useState } from 'react';
import { ProjectEditor } from '@/components/ProjectEditor';
import type { ProjectEditorBaseline } from '@/lib/client/types';
import { baseline, preview, projectId, repoId } from './projectEditorFixtures';

function show(base = baseline, readOnly = false) {
  const projectRequest = vi.fn().mockResolvedValue({ kind: 'editor', baseline: base });
  const close = vi.fn();
  render(<ProjectEditor connection={{ projectRequest } as never} projectId={projectId} readOnly={readOnly} close={close} />);
  return { projectRequest, close };
}
const editName = async (value = 'My draft') => { const input = await screen.findByLabelText('Project name'); fireEvent.change(input, { target: { value } }); return input; };

describe('project metadata editor', () => {
  it('sends one complete metadata candidate, previews server changes, saves and announces success', async () => {
    const h = show(); await editName();
    fireEvent.click(screen.getByLabelText('Primary repository 1'));
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor_preview', preview });
    fireEvent.click(screen.getByRole('button', { name: 'Preview changes' }));
    expect(await screen.findByRole('region', { name: 'Metadata change preview' })).toHaveProperty('textContent', expect.stringContaining('reauthorized'));
    const candidate = { opening_revision: 'r1', metadata: { name: 'My draft', repos: [{ kind: 'existing', id: repoId }], primary: { kind: 'existing', value: repoId }, setup_source: 'project' }, config: [] };
    expect(h.projectRequest).toHaveBeenLastCalledWith({ op: 'editor_preview', project_id: projectId, candidate });
    const saved = { ...baseline, revision: 'r2', name: 'My draft' };
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor_save', result: { outcome: 'saved', revision: 'r2', baseline: saved } });
    fireEvent.submit(screen.getByLabelText('Project name').closest('form')!);
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Project metadata saved.'));
    expect(h.projectRequest).toHaveBeenLastCalledWith({ op: 'editor_save', project_id: projectId, candidate });
    expect(screen.getByRole('button', { name: 'Save metadata' })).toHaveProperty('disabled', true);
  });

  it('keeps every section after field validation failure, associates errors and focuses the announced summary', async () => {
    const h = show(); await editName('');
    fireEvent.change(screen.getByLabelText('Setup source'), { target: { value: 'primaryRepo' } });
    fireEvent.click(screen.getByRole('button', { name: 'Add repository' }));
    fireEvent.change(screen.getByLabelText('Repository path'), { target: { value: '/my/new/path' } });
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor_save', result: { outcome: 'refused', baseline, issues: [
      { code: 'project_name_invalid', field: { field: 'name' }, message: 'Enter a project name.' },
      { code: 'project_binding_unauthorized', field: { field: 'repo', at: 1 }, message: 'Choose an authorized root.' },
    ] } });
    fireEvent.click(screen.getByRole('button', { name: 'Save metadata' }));
    const alert = await screen.findByRole('alert', { name: 'Project errors' });
    await waitFor(() => expect(document.activeElement).toBe(alert));
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', '');
    expect(screen.getByLabelText('Setup source')).toHaveProperty('value', 'primaryRepo');
    expect(screen.getByLabelText('Repository path')).toHaveProperty('value', '/my/new/path');
    for (const name of ['Project name', 'Repository path']) {
      const input = screen.getByLabelText(name);
      expect(input.getAttribute('aria-invalid')).toBe('true');
      expect(document.getElementById(input.getAttribute('aria-describedby')!)?.textContent).toBeTruthy();
    }
    expect(screen.getByRole('button', { name: 'Save metadata' })).toHaveProperty('disabled', false);
  });

  it('refreshes a stale baseline without changing input or revision until explicit review and revalidation', async () => {
    const h = show(); await editName();
    const latest = { ...baseline, revision: 'r2', name: 'Renamed elsewhere', repos: [{ ...baseline.repos[0]!, source: '/changed/root' }] };
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor_save', result: { outcome: 'refused', baseline: latest, issues: [{ code: 'project_revision_conflict', field: { field: 'revision' }, message: 'The project changed.' }] } });
    fireEvent.click(screen.getByRole('button', { name: 'Save metadata' }));
    const current = await screen.findByRole('region', { name: 'Latest project details' });
    expect(current.textContent).toContain('Renamed elsewhere'); expect(current.textContent).toContain('/changed/root');
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', 'My draft');
    expect(screen.getByRole('button', { name: 'Save metadata' })).toHaveProperty('disabled', true);
    expect(h.projectRequest).toHaveBeenCalledTimes(2);
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor_preview', preview: { ...preview, baseline_revision: 'r2' } });
    fireEvent.click(screen.getByRole('button', { name: 'Keep draft and review against latest' }));
    await screen.findByText('Changes are ready to save.');
    expect(h.projectRequest.mock.lastCall?.[0]).toMatchObject({ op: 'editor_preview', candidate: { opening_revision: 'r2', metadata: { name: 'My draft' }, config: [] } });
    expect(screen.queryByRole('region', { name: 'Latest project details' })).toBeNull();
    expect(h.projectRequest.mock.calls.filter(([r]) => r.op === 'editor_save')).toHaveLength(1);
  });

  it('blocks stale retries if refreshing the baseline fails, then reloads without losing the draft', async () => {
    const h = show(); await editName();
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor_preview', preview: { ...preview, ok: false, baseline_revision: 'r2', issues: [{ code: 'project_revision_conflict', field: { field: 'revision' }, message: 'Project changed.' }] } }).mockRejectedValueOnce(new Error('Latest details are unavailable.'));
    fireEvent.click(screen.getByRole('button', { name: 'Preview changes' }));
    await screen.findByText('Latest details are unavailable.');
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', 'My draft');
    expect(screen.getByRole('button', { name: 'Save metadata' })).toHaveProperty('disabled', true);
    fireEvent.submit(screen.getByLabelText('Project name').closest('form')!);
    expect(h.projectRequest).toHaveBeenCalledTimes(3);
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor', baseline: { ...baseline, revision: 'r2' } });
    fireEvent.click(screen.getByRole('button', { name: 'Refresh latest project details' }));
    await screen.findByRole('region', { name: 'Latest project details' });
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', 'My draft');
    expect(h.projectRequest.mock.lastCall?.[0]).toEqual({ op: 'editor_open', project_id: projectId });
  });

  it('retains the draft while refreshing availability after a lease refusal', async () => {
    const h = show(); await editName();
    const blocked = { ...baseline, actions: { actions: baseline.actions.actions.map(a => a.action === 'edit_metadata' ? { ...a, unavailable: 'in_use', hint: 'Wait until setup editing finishes.' } : a) } };
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor_save', result: { outcome: 'refused', baseline: blocked, issues: [{ code: 'project_in_use', field: { field: 'lease' }, message: 'Setup is in use.' }] } });
    fireEvent.click(screen.getByRole('button', { name: 'Save metadata' }));
    await screen.findByText('Wait until setup editing finishes.');
    expect(screen.queryByRole('button', { name: 'Save metadata' })).toBeNull();
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', 'My draft');
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor', baseline });
    fireEvent.click(screen.getByRole('button', { name: 'Refresh latest project details' }));
    await screen.findByRole('region', { name: 'Latest project details' });
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor_preview', preview });
    fireEvent.click(screen.getByRole('button', { name: 'Keep draft and review against latest' }));
    await screen.findByText('Changes are ready to save.');
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', 'My draft');
    expect(screen.getByRole('button', { name: 'Save metadata' })).toHaveProperty('disabled', false);
  });

  it('keeps input after a transport failure', async () => {
    const h = show(); await editName();
    h.projectRequest.mockRejectedValueOnce(new Error('Connection interrupted.'));
    fireEvent.click(screen.getByRole('button', { name: 'Save metadata' }));
    await screen.findByText('Connection interrupted.');
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', 'My draft');
    expect(screen.getByRole('status').textContent).toContain('retained');
  });

  it('renders owner-shell guidance with no approval, deletion or configuration controls, even with owner-like data', async () => {
    const h = show({ ...baseline, config: [{ key: 'agents.default', effective_value: 'claude', provenance: 'global', settable: true }], actions: { actions: baseline.actions.actions.map(a => ({ ...a, unavailable: undefined })) } });
    await screen.findByLabelText('Project name');
    const guidance = screen.getByRole('complementary', { name: 'Owner shell guidance' });
    expect(guidance.textContent).toContain('awman project approve'); expect(guidance.textContent).toContain('--config-set');
    expect(screen.queryByRole('button', { name: /approve|delete|settings|config/i })).toBeNull();
    expect(screen.queryByLabelText('agents.default')).toBeNull();
    expect(h.projectRequest).toHaveBeenCalledExactlyOnceWith({ op: 'editor_open', project_id: projectId });
  });

  it.each(['observer', 'needs_approval', 'missing'] as const)('presents %s decisions without a metadata mutation route', async mode => {
    const base: ProjectEditorBaseline = { ...baseline, read_only: mode === 'needs_approval', actions: { actions: mode === 'missing' ? [] : baseline.actions.actions.map(a => a.action === 'edit_metadata' ? { ...a, unavailable: mode, hint: 'Owner review is required.' } : a) } };
    const h = show(base); await screen.findByLabelText('Project name');
    expect(screen.getByLabelText('Project name').matches(':disabled')).toBe(true);
    expect(screen.queryByRole('button', { name: 'Save metadata' })).toBeNull();
    fireEvent.submit(screen.getByLabelText('Project name').closest('form')!);
    expect(h.projectRequest).toHaveBeenCalledTimes(1);
  });

  it('keeps and discards drafts with keyboard focus restoration and Escape backs out of discard first', async () => {
    const projectRequest = vi.fn().mockResolvedValue({ kind: 'editor', baseline });
    function View() { const [open, setOpen] = useState(false); return <><button onClick={() => setOpen(true)}>Project trigger</button>{open && <ProjectEditor connection={{ projectRequest } as never} projectId={projectId} readOnly={false} close={() => setOpen(false)} />}</>; }
    render(<View />); const trigger = screen.getByRole('button', { name: 'Project trigger' }); trigger.focus(); fireEvent.click(trigger);
    const input = await editName(); expect(document.activeElement).toBe(input);
    fireEvent.keyDown(document, { key: 'Escape' });
    const keep = screen.getByRole('button', { name: 'Keep editing' }); expect(document.activeElement).toBe(keep);
    fireEvent.keyDown(document, { key: 'Escape' });
    await waitFor(() => expect(document.activeElement).toBe(input));
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', 'My draft');
    fireEvent.keyDown(document, { key: 'Escape' }); fireEvent.click(screen.getByRole('button', { name: 'Discard changes' }));
    expect(screen.queryByRole('dialog')).toBeNull(); expect(document.activeElement).toBe(trigger);
    expect(projectRequest).toHaveBeenCalledTimes(1);
  });

  it('traps focus around enabled controls and keeps a save in flight from being dismissed or duplicated', async () => {
    const h = show(); await editName();
    const done = screen.getByRole('button', { name: 'Cancel' }); done.focus(); fireEvent.keyDown(done, { key: 'Tab' });
    expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Close' }));
    let finish: (v: unknown) => void = () => {};
    h.projectRequest.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
    fireEvent.submit(screen.getByLabelText('Project name').closest('form')!);
    expect(screen.getByRole('status').textContent).toContain('Saving');
    fireEvent.keyDown(document, { key: 'Escape' }); fireEvent.submit(screen.getByLabelText('Project name').closest('form')!);
    expect(h.close).not.toHaveBeenCalled(); expect(h.projectRequest).toHaveBeenCalledTimes(2);
    await act(async () => finish({ kind: 'editor_save', result: { outcome: 'saved', revision: 'r2', baseline: { ...baseline, revision: 'r2' } } }));
    expect(within(screen.getByRole('dialog')).getByRole('status').textContent).toContain('saved');
  });

  it('removing the primary sends an explicit unselected primary, never an out-of-range index', async () => {
    const h = show(); await editName();
    fireEvent.click(screen.getByRole('button', { name: 'Remove binding 1' }));
    h.projectRequest.mockResolvedValueOnce({ kind: 'editor_preview', preview: { ...preview, ok: false, issues: [{ code: 'project_primary_required', field: { field: 'primary' }, message: 'Choose a primary.' }] } });
    fireEvent.click(screen.getByRole('button', { name: 'Preview changes' }));
    await waitFor(() => expect(h.projectRequest.mock.lastCall?.[0]).toMatchObject({ op: 'editor_preview', candidate: { metadata: { repos: [], primary: { kind: 'unselected' } } } }));
    expect(JSON.stringify(h.projectRequest.mock.lastCall?.[0])).not.toContain('-1');
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', 'My draft');
  });
});
