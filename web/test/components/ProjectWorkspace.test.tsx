// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen, within } from '@testing-library/react';
vi.mock('@/components/TerminalPanel', () => ({ TerminalPanel: () => <div data-key-context="terminal" tabIndex={0}>Contract terminal</div> }));
import { Workspace } from '@/components/Workspace';
import type { OutboundFrame } from '@/lib/client/frontendSocket';
import type { ProjectEntry } from '@/lib/client/types';
import { baseline, actions } from './projectEditorFixtures';
import { harness, request } from '../screens/helpers';

afterEach(() => { sessionStorage.clear(); });

const PROJECT_ID = '11111111-2222-4333-8444-555555555555';
const API_REPO = 'aaaaaaaa-1111-4222-8333-444444444444';
const WEB_REPO = 'bbbbbbbb-1111-4222-8333-444444444444';

/** Render a workspace with Default and one named project, the existing tab in `owner`. */
function show({ owner, selected }: { owner: 'default' | 'named'; selected: 'default' | 'named' }) {
  const h = harness();
  const tab = { ...h.s.tabs[0]!, workflow: null, execution_phase: { phase: 'running' as const, command: 'exec workflow ship' } };
  h.s.tabs = [tab];
  const base = { status: { state: 'ready' as const }, last_tab: null, attention: 0, revision: null };
  const defaultEntry: ProjectEntry = { ...base, id: null, name: 'Default', abbreviation: 'D', tabs: owner === 'default' ? [tab.tab_id] : [], setup_source: null, repos: [] };
  const named: ProjectEntry = { ...base, id: PROJECT_ID, actions, name: 'Payments', abbreviation: 'PA', tabs: owner === 'named' ? [tab.tab_id] : [], setup_source: 'project', revision: 'r1', repos: [
    { id: API_REPO, slug: 'api', root_display: '/work/api', mount_scope: 'gitRoot', guest_path: '/workspace/repos/api', is_primary: true, available: true },
    { id: WEB_REPO, slug: 'web', root_display: '/work/web', mount_scope: 'gitRoot', guest_path: '/workspace/repos/web', is_primary: false, available: true },
  ] };
  h.s.projects = { revision: 1, sidebar_visible: true, selected: selected === 'named' ? PROJECT_ID : null, entries: [defaultEntry, named], malformed: [] };
  h.store.applySnapshot(h.s);
  render(<Workspace client={h.client} connection={h.connection} launchContext="lc_default" listenerName="loopback" squadAvailable={true} reconnect={vi.fn()} />);
  return { ...h, tab };
}
const openFrames = (send: { mock: { calls: [OutboundFrame][] } }) => send.mock.calls.map(([frame]) => frame).filter(frame => frame.type === 'open_tab');

describe('empty project first tab (F13)', () => {
  it('an empty Default project opens a tab through the Default root/path picker while a named project runs', async () => {
    const h = show({ owner: 'named', selected: 'default' });
    expect(screen.getByRole('heading', { name: 'No tabs in Default' })).toBeTruthy();
    const open = screen.getByRole('button', { name: 'Open first tab' }) as HTMLButtonElement;
    expect(open.disabled).toBe(false);
    fireEvent.click(open);
    const dialog = await screen.findByRole('dialog', { name: 'new_tab' });
    await within(dialog).findByRole('option', { name: /Project/ });
    expect((within(dialog).getByLabelText('Path') as HTMLInputElement).value).toBe('/repo');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Open' }));
    expect(openFrames(h.send)).toEqual([{ type: 'open_tab', dir: '/repo', options: { kind: 'normal', annotations: {}, startup: 'ready' } }]);
    expect(h.uiRequest).toHaveBeenCalledWith({ request: 'open_tab', dir: '/repo' });
  });

  it('an empty named project opens a tab through its binding picker and keeps engine errors visible', async () => {
    const h = show({ owner: 'default', selected: 'named' });
    expect(screen.getByRole('heading', { name: 'No tabs in Payments' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Open first tab' }));
    const dialog = screen.getByRole('dialog', { name: 'Open a tab in Payments' });
    expect(within(dialog).queryByLabelText('Root')).toBeNull();
    fireEvent.change(within(dialog).getByRole('combobox', { name: 'Repository' }), { target: { value: WEB_REPO } });
    fireEvent.change(within(dialog).getByRole('textbox', { name: 'Subdirectory (optional)' }), { target: { value: ' src ' } });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Open tab' }));
    expect(openFrames(h.send)).toEqual([{ type: 'open_tab', dir: '', options: { kind: 'normal', annotations: {}, startup: 'ready', project: { project_id: PROJECT_ID, primary: WEB_REPO, subdir: 'src' } } }]);
    act(() => h.emit({ type: 'notice', level: 'error', text: 'project_repo_unavailable' }));
    expect(within(dialog).getByRole('alert').textContent).toBe('project_repo_unavailable');
    expect((within(dialog).getByRole('button', { name: 'Open tab' }) as HTMLButtonElement).disabled).toBe(false);
  });
});

describe('tab-list New tab follows the selected project (F14)', () => {
  it('in a named project it opens the binding picker and sends the project id', () => {
    const h = show({ owner: 'named', selected: 'named' });
    fireEvent.click(document.querySelector<HTMLButtonElement>('.current-tab')!);
    fireEvent.click(within(screen.getByRole('dialog', { name: 'Workspace tabs' })).getByRole('button', { name: 'New tab' }));
    expect(screen.queryByRole('dialog', { name: 'Workspace tabs' })).toBeNull();
    const dialog = screen.getByRole('dialog', { name: 'Open a tab in Payments' });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Open tab' }));
    expect(openFrames(h.send)).toEqual([{ type: 'open_tab', dir: '', options: { kind: 'normal', annotations: {}, startup: 'ready', project: { project_id: PROJECT_ID, primary: API_REPO } } }]);
  });

  it('in Default it keeps the Default root/path picker without a project', async () => {
    const h = show({ owner: 'default', selected: 'default' });
    fireEvent.click(document.querySelector<HTMLButtonElement>('.current-tab')!);
    fireEvent.click(within(screen.getByRole('dialog', { name: 'Workspace tabs' })).getByRole('button', { name: 'New tab' }));
    const dialog = await screen.findByRole('dialog', { name: 'new_tab' });
    await within(dialog).findByRole('option', { name: /Project/ });
    fireEvent.change(within(dialog).getByLabelText('Path'), { target: { value: '/repo/sub' } });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Open' }));
    expect(openFrames(h.send)).toEqual([{ type: 'open_tab', dir: '/repo/sub', options: { kind: 'normal', annotations: {}, startup: 'ready' } }]);
  });
});


describe('project details entry', () => {
  it('opens the unselected project without switching tabs, including an empty selected project', async () => {
    const h = show({ owner: 'named', selected: 'default' });
    const projectRequest = vi.fn().mockResolvedValue({ kind: 'editor', baseline: { ...baseline, project_id: PROJECT_ID } });
    Object.assign(h.connection, { projectRequest });
    fireEvent.click(screen.getAllByRole('button', { name: 'Project details: Payments' })[0]!);
    await screen.findByLabelText('Project name');
    expect(projectRequest).toHaveBeenCalledExactlyOnceWith({ op: 'editor_open', project_id: PROJECT_ID });
    expect(h.store.get().snapshot?.projects?.selected).toBeNull();
    expect(screen.getByRole('heading', { name: 'No tabs in Default' })).toBeTruthy();
  });

  it('retains the editor draft when a background engine dialog arrives', async () => {
    const h = show({ owner: 'default', selected: 'default' });
    Object.assign(h.connection, { projectRequest: vi.fn().mockResolvedValue({ kind: 'editor', baseline: { ...baseline, project_id: PROJECT_ID } }) });
    fireEvent.click(screen.getAllByRole('button', { name: 'Project details: Payments' })[0]!);
    fireEvent.change(await screen.findByLabelText('Project name'), { target: { value: 'Unsaved edit' } });
    act(() => h.emit({ type: 'dialog_request', dialog_id: 'background', tab_id: h.tab.tab_id, request: request('yes_no') }));
    expect(screen.getByLabelText('Project name')).toHaveProperty('value', 'Unsaved edit');
    expect(screen.getByRole('dialog', { name: 'Project details' })).toBeTruthy();
    expect(h.store.get().dialogs.some(d => d.dialogId === 'background')).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Close' }));
    fireEvent.click(screen.getByRole('button', { name: 'Discard changes' }));
    expect(screen.getByRole('dialog', { name: request('yes_no').title })).toBeTruthy();
  });
});
