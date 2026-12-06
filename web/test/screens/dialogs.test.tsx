// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { useEffect } from 'react';
vi.mock('@/components/TerminalPanel', () => ({ TerminalPanel: ({ onMounted }: { onMounted?: () => void }) => { useEffect(() => onMounted?.(), [onMounted]); return <div>Inline hub terminal</div>; } }));
import { DialogRenderer } from '@/components/Dialogs';
import { harness, request } from './helpers';
import type { DialogRequest } from '@/lib/client/types';
afterEach(cleanup);
function show(r: DialogRequest) { const h = harness(); render(<DialogRenderer dialog={{ dialogId: 'dlg_first', tabId: h.s.tabs[0]!.tab_id, request: r }} client={h.client} connection={h.connection} />); return h; }
function answer(h: ReturnType<typeof harness>, response: unknown) { expect(h.send).toHaveBeenLastCalledWith({ type: 'dialog_response', dialog_id: 'dlg_first', response }); }

describe('engine dialogs', () => {
  it.each(['Agent is working', 'Agent is idle', 'Agent reported done', 'Agent is waiting for input', 'Agent reported an error'])('keeps a running report out of the failure banner: %s', status => {
    const board = { ...request('workflow_control_board'), can_dismiss: true };
    show({ ...board, status_line: status, failure_lines: [] });
    expect(screen.getByRole('dialog', { name: 'Workflow Control (step running)' })).toBeTruthy();
    expect(screen.getByRole('status').textContent).toBe(status);
    expect(screen.queryByRole('alert')).toBeNull();
    cleanup();
    // Older engines sent the same text as failure details.
    show({ ...board, failure_lines: [status] });
    expect(screen.getByRole('dialog', { name: 'Workflow Control (step running)' })).toBeTruthy();
    expect(screen.getByRole('status').textContent).toBe(status);
    expect(screen.queryByRole('alert')).toBeNull();
    cleanup();
    show({ ...board, can_dismiss: false, failure_lines: ['Exit code: 1'] });
    expect(screen.getByRole('dialog', { name: 'Workflow Control — step failed' })).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toBe('Exit code: 1');
  });
  it.each(['yes_no', 'yes_no_cancel'] as const)('renders %s wording and yes/no outcomes', kind => { const r = request(kind); const h = show(r); expect(screen.getByText(r.body)).toBeTruthy(); fireEvent.click(screen.getByRole('button', { name: 'Yes' })); answer(h, { kind: 'yes' }); expect(screen.getByText(/Waiting for the engine/)).toBeTruthy(); });
  it('supports explicit no and cancel', () => { const h = show(request('yes_no_cancel')); fireEvent.click(screen.getByRole('button', { name: 'Cancel' })); answer(h, { kind: 'cancel' }); });
  it.each(['text_input', 'multiline_input'] as const)('submits %s through the engine', kind => { const h = show(request(kind)); const input = screen.getByRole('textbox'); fireEvent.change(input, { target: { value: 'hello\nworld' } }); fireEvent.click(screen.getByRole('button', { name: kind === 'text_input' ? 'OK' : 'Submit' })); answer(h, { kind: 'text', value: kind === 'text_input' ? 'helloworld' : 'hello\nworld' }); });
  it('clears secret DOM input after submit, without a persistent draft', () => { const r = request('secret_input'); const h = show(r); const input = screen.getByLabelText(r.prompt) as HTMLInputElement; expect(input.type).toBe('password'); expect(input.autocomplete).toBe('off'); fireEvent.change(input, { target: { value: 'sensitive-token' } }); fireEvent.click(screen.getByRole('button', { name: 'OK' })); answer(h, { kind: 'secret', value: 'sensitive-token' }); expect(input.value).toBe(''); expect(document.body.textContent).not.toContain('sensitive-token'); expect(sessionStorage.length).toBe(0); expect(localStorage.length).toBe(0); });
  it('canceling a text form never submits the text', () => { const h = show(request('secret_input')); fireEvent.click(screen.getByRole('button', { name: 'Cancel' })); expect(h.send).toHaveBeenCalledTimes(1); answer(h, { kind: 'dismissed' }); });
  it('clears secrets after a failed send too', () => { const h = show(request('secret_input')); h.send.mockImplementationOnce(() => { throw new Error('transport'); }); const input = screen.getByLabelText('Paste a token:') as HTMLInputElement; fireEvent.change(input, { target: { value: 'secret' } }); fireEvent.click(screen.getByRole('button', { name: 'OK' })); expect(input.value).toBe(''); expect(screen.getByRole('alert').textContent).not.toContain('secret'); });
  it.each(['list_picker', 'kind_select'] as const)('selects an engine index in %s', kind => { const h = show(request(kind)); fireEvent.keyDown(document, { key: 'ArrowDown' }); fireEvent.click(screen.getByRole('button', { name: 'Select' })); answer(h, { kind: 'index', value: 1 }); });
  it('maps mount scope to the actual engine r/c outcomes', () => { const h = show(request('mount_scope')); fireEvent.click(screen.getByRole('button', { name: 'Git root' })); answer(h, { kind: 'char', value: 'r' }); });
  it.each([['agent_setup', 'Fallback to claude', 'f'], ['agent_auth', 'Decline once', 'o'], ['custom', 'Squash', 's']] as const)('renders offered %s choices', (kind, label, value) => { const h = show(request(kind)); fireEvent.click(screen.getByRole('button', { name: label })); answer(h, { kind: 'char', value }); });
  it('uses request-provided character choices without interpreting body HTML', () => { const h = show({ kind: 'custom', title: '<script>bad</script>', body: '<img src=x onerror=bad()>', keys: [['x', 'Continue']] }); expect(document.querySelector('img,script')).toBeNull(); fireEvent.keyDown(screen.getByRole('button', { name: 'Continue' }), { key: 'x' }); answer(h, { kind: 'char', value: 'x' }); });
  it('keeps review approval gated until the entire body is visible', () => {
    const original = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'scrollHeight'); Object.defineProperty(HTMLElement.prototype, 'scrollHeight', { configurable: true, get: () => 1000 });
    try { const h = show(request('review')); const approve = screen.getByRole('button', { name: 'Approve' }) as HTMLButtonElement; expect(approve.disabled).toBe(true); const body = screen.getByLabelText('Review body'); Object.defineProperty(body, 'clientHeight', { value: 400 }); Object.defineProperty(body, 'scrollTop', { value: 600, writable: true }); fireEvent.scroll(body); expect(approve.disabled).toBe(false); fireEvent.click(approve); answer(h, { kind: 'char', value: 'a' }); } finally { if (original) Object.defineProperty(HTMLElement.prototype, 'scrollHeight', original); else Reflect.deleteProperty(HTMLElement.prototype, 'scrollHeight'); }
  });
  it('renders workflow board availability and all wire decisions', () => { const r = request('workflow_control_board'); const h = show(r); expect((screen.getByRole('button', { name: '↓ Next: same container' }) as HTMLButtonElement).disabled).toBe(true); expect(screen.getByText(r.continue_unavailable_reason!)).toBeTruthy(); fireEvent.click(screen.getByRole('button', { name: '↑ Restart' })); answer(h, { kind: 'char', value: '^' }); });
  it.each([['→ Next: new container', '>'], ['↓ Next: same container', 'v'], ['← Back', '<'], ['Retry', 'r'], ['Finish', 'f'], ['Abort', 'a'], ['Pause', 'p']] as const)('board %s emits %s', (label, value) => { const h = show({ ...request('workflow_control_board'), can_go_back: true, can_continue_current: true, retry_failed_step: 'failed-peer' }); fireEvent.click(screen.getByRole('button', { name: label })); answer(h, { kind: 'char', value }); });
  it('step confirmation advances and opens board using W', () => { const h = show(request('workflow_step_confirm')); fireEvent.click(screen.getByRole('button', { name: 'Workflow' })); answer(h, { kind: 'char', value: 'W' }); });
  it('yolo countdown is engine timed and cancel uses a distinct frame', () => { const h = show(request('workflow_yolo_countdown')); expect(screen.getByText('Auto-advancing in 42s')).toBeTruthy(); fireEvent.click(screen.getByRole('button', { name: 'Cancel countdown' })); expect(h.send).toHaveBeenCalledWith({ type: 'cancel_countdown', tab_id: h.s.tabs[0]!.tab_id, step_name: 'implement' }); });
  it('yolo board sends a workflow request', () => { const h = show(request('workflow_yolo_countdown')); fireEvent.click(screen.getByRole('button', { name: 'Workflow' })); expect(h.send).toHaveBeenCalledWith({ type: 'workflow_request', tab_id: h.s.tabs[0]!.tab_id, request: { request: 'open_control_board', step_name: 'implement' } }); });
  it.each(['quit_confirm', 'close_tab_confirm', 'workflow_cancel_confirm'] as const)('fetches Layer 2 wording for relayed %s', async kind => { const h = show(request(kind)); await screen.findByText(`Engine wording for ${kind}`); expect(h.api.prompt).toHaveBeenCalledWith(kind, {}); fireEvent.click(screen.getByRole('button', { name: kind === 'workflow_cancel_confirm' ? 'Cancel workflow' : 'Quit awman' })); answer(h, kind === 'workflow_cancel_confirm' ? { kind: 'char', value: 'a' } : { kind: 'yes' }); expect(h.send.mock.calls.every(call => (call[0] as { type: string } | undefined)?.type !== 'quit')).toBe(true); });
  it('never answers a loading or key-setup notice', async () => { const h = show(request('loading')); fireEvent.keyDown(document, { key: 'Escape' }); expect(h.send).not.toHaveBeenCalled(); cleanup(); const next = show(request('key_setup_notice')); fireEvent.click(screen.getByRole('button', { name: 'Dismiss' })); expect(next.send).not.toHaveBeenCalled(); });
  it('releases only after mounting the inline hub terminal and restores without a terminal', async () => { const r = request('terminal_release'); const h = show({ ...r, terminal_id: 'term_inline' }); await waitFor(() => answer(h, { kind: 'yes' })); expect(screen.getByText('Inline hub terminal')).toBeTruthy(); cleanup(); const next = show(request('terminal_restore')); await waitFor(() => answer(next, { kind: 'dismissed' })); });
  it('read-only frontends cannot answer', () => { const h = harness(); render(<DialogRenderer dialog={{ dialogId: 'dlg_x', tabId: 'tab_x', request: request('yes_no') }} client={h.client} connection={h.connection} readOnly />); fireEvent.click(screen.getByRole('button', { name: 'Yes' })); expect(h.send).not.toHaveBeenCalled(); });
  it('traps focus and restores the previous target', () => { const before = document.createElement('button'); document.body.append(before); before.focus(); show(request('yes_no')); const buttons = screen.getAllByRole('button').filter(b => b !== before); const last = buttons.at(-1)!; last.focus(); fireEvent.keyDown(last, { key: 'Tab' }); expect(document.activeElement).toBe(buttons[0]); act(() => cleanup()); expect(document.activeElement).toBe(before); before.remove(); });
});
it('uses failure wording for an agent error countdown without inventing an advance', () => { show({ ...request('workflow_yolo_countdown'), countdown_kind: 'agent_error', remaining_secs: 10 }); expect(screen.getByRole('dialog', { name: '⚠️ Step fails in 10s' })).toBeTruthy(); expect(screen.getByText('Agent reported an error: failing step in 10s')).toBeTruthy(); });
it('renders prose and prerequisite review bodies as untrusted text', async () => { const fixtures = (await import('../lib/fixtures/dialog-requests.json')).default as DialogRequest[]; const reviews = fixtures.filter((r): r is Extract<DialogRequest, { kind: 'review' }> => r.kind === 'review' && r.body.kind !== 'exact'); expect(reviews.length).toBe(2); for (const r of reviews) { const h = show(r); expect(screen.getByRole('dialog', { name: r.title })).toBeTruthy(); if (r.body.kind === 'prerequisites') expect(screen.getByText('commits need a git identity')).toBeTruthy(); else expect(screen.getByLabelText('Review body').textContent).toContain(r.body.value); expect(document.querySelector('script,img')).toBeNull(); expect(h.send).not.toHaveBeenCalled(); cleanup(); } });
it('review Stop interrupts once without sending Dismissed or approval', () => {
  const h = show(request('review')); fireEvent.click(screen.getByRole('button', { name: 'Stop' }));
  answer(h, { kind: 'interrupted' }); fireEvent.click(screen.getByRole('button', { name: 'Stop' })); expect(h.send).toHaveBeenCalledTimes(1);
});
it('keeps satisfied prerequisite details behind an accessible disclosure', async () => {
  const fixtures = (await import('../lib/fixtures/dialog-requests.json')).default as DialogRequest[];
  const r = structuredClone(fixtures.find(r => r.kind === 'review' && r.body.kind === 'prerequisites')) as Extract<DialogRequest, { kind: 'review' }>;
  if (r.body.kind !== 'prerequisites') throw new Error('Missing prerequisites fixture');
  r.body.value.checks[0]!.status = 'satisfied'; show(r);
  const toggle = screen.getByRole('button', { name: 'Satisfied prerequisites' });
  expect(screen.queryByText('commits need a git identity')).toBeNull(); fireEvent.click(toggle);
  expect(toggle.getAttribute('aria-expanded')).toBe('true'); expect(screen.getByText('commits need a git identity')).toBeTruthy();
});

it('labels compact work item choices and submits the selected engine key', () => {
  const h = show({ ...request('review'), title: 'Choose the work item', body: { kind: 'prose', value: '[1] API work item\n\n[2] Web work item' }, keys: [['1', 'API work item'], ['2', 'Web work item']], gated_keys: [], compact_keys: ['1', '2'] });
  expect(screen.getByLabelText('Review body').textContent).toContain('[2] Web work item');
  fireEvent.click(screen.getByRole('button', { name: 'Select 2' }));
  answer(h, { kind: 'char', value: '2' });
});
