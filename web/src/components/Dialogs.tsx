'use client';
import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import type { DaemonClient } from '@/lib/client/daemonClient';
import type { FrontendConnection } from '@/lib/client/frontendSocket';
import type { CountdownView, ShownDialog } from '@/lib/client/countdown';
import type { DialogRequest, DialogRequestOf, DialogResponse, KeyChoice, PromptKind, PromptView, WorkflowChoice } from '@/lib/client/types';
import { FRONTEND_CHOICE } from '@/lib/client/types';
import type { DialogScope, PromptKey, WebAction } from '@/lib/keys/keymap';
import { isTextInput } from '@/lib/keys/useShortcuts';
import { useScreenShortcuts as useShortcuts } from './ui';
import { countdownPresentation } from './presentation';
import { ConfigEditor } from './ConfigEditor';
import { TerminalPanel } from './TerminalPanel';
import { Modal, VirtualList, errorText } from './ui';

/** An engine question's own keys, as the request carries them (a Layer 2 prompt's choices); the web adds none. */
/** Layer 2 names Esc after the dismissal answer (`prompts::dismiss_label`).
 *  When that answer is one of the offered choices its own button already
 *  gives it, so no second button with the same label is drawn; Esc still
 *  dismisses. */
function dismissIsChoice(r: { keys: [string, string][]; dismiss_label: string }): boolean {
  return r.keys.some(([, label]) => label === r.dismiss_label);
}

export function promptKeys(r: DialogRequest | CountdownView): PromptKey[] {
  if (r.kind === 'mount_scope') return r.prompt.choices.map(c => ({ key: c.key, label: c.label }));
  // A '\n' choice is answered with Enter (see `submit`).
  if (r.kind === 'custom' || r.kind === 'review') return r.keys.map(([key, label]) => ({ key: key === '\n' ? 'Enter' : key, label }));
  return [];
}

export function dialogScope(r: DialogRequest | CountdownView): DialogScope {
  switch (r.kind) {
    case 'yes_no': return r.kind;
    case 'text_input': case 'secret_input': return 'text';
    case 'multiline_input': return 'multiline';
    case 'list_picker': case 'kind_select': return 'list';
    case 'config_show': return 'config';
    case 'workflow_control_board': return 'control_board';
    case 'workflow_step_confirm': return 'step_confirm';
    case 'workflow_yolo_countdown': return 'yolo';
    case 'mount_scope': return r.kind;
    default: return 'other';
  }
}
/**
 * The countdown banner is nonmodal, so Escape is decided by focus: it cancels
 * the countdown only from the banner itself or when nothing more specific has
 * focus. Escape inside the inspector, a menu or a field belongs to them.
 */
export function countdownOwnsEscape(): boolean {
  const active = document.activeElement;
  return !active || active === document.body || active === document.documentElement || !!active.closest('.embedded-banner');
}
export function usePrompt(client: DaemonClient, kind: PromptKind | null, params?: Record<string, string>) {
  const [prompt, setPrompt] = useState<PromptView | null>(null);
  const [error, setError] = useState('');
  const key = JSON.stringify(params ?? {});
  useEffect(() => {
    let live = true; setPrompt(null); setError('');
    if (kind) void client.prompt(kind, JSON.parse(key) as Record<string, string>).then(p => { if (live) setPrompt(p); }).catch(e => { if (live) setError(errorText(e)); });
    return () => { live = false; };
  }, [client, kind, key]);
  return { prompt, error };
}
/** The web's key binding and glyph for each board choice; the label is the engine's. */
const BOARD_ACTION: Partial<Record<WorkflowChoice, WebAction>> = {
  launch_next: 'wfc.nextNewContainer', continue_current: 'wfc.nextSameContainer', restart_current: 'wfc.restart', cancel_to_previous: 'wfc.back',
  finish_workflow: 'wfc.finish', retry_failed_step: 'wfc.retryFailedPeer', pause: 'wfc.pause', abort: 'wfc.abort',
};
const BOARD_CHOICE_ACTIONS = new Set<WebAction>(Object.values(BOARD_ACTION));
const BOARD_GLYPH: Partial<Record<WorkflowChoice, string>> = { launch_next: '→', continue_current: '↓', restart_current: '↑', cancel_to_previous: '←' };
const DANGER_CHOICES = new Set<WorkflowChoice>(['abort', 'retry_failed_step']);
/** Choices that end work or close something: shown with danger styling. */
const DESTRUCTIVE_CHOICES = new Set<string>([FRONTEND_CHOICE.quit, FRONTEND_CHOICE.closeTab, FRONTEND_CHOICE.cancelWorkflow]);
export function PromptButtons({ prompt, choose, disabled = false }: { prompt: PromptView; choose: (value: string) => void; disabled?: boolean }) {
  return <div className="actions">{prompt.choices.map((c, i) => <button className={DESTRUCTIVE_CHOICES.has(c.value) ? 'secondary danger' : i === 0 ? '' : 'secondary'} key={c.key} disabled={disabled} onClick={() => choose(c.value)}>{c.label}</button>)}</div>;
}

export function ReviewBody({ request, onEnd }: { request: DialogRequestOf<'review'>; onEnd: () => void }) {
  const [satisfied, setSatisfied] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const check = useCallback(() => { const node = ref.current; if (node && node.scrollHeight - node.scrollTop <= node.clientHeight + 2) onEnd(); }, [onEnd]);
  useLayoutEffect(() => { check(); const node = ref.current; const observer = typeof ResizeObserver === 'function' ? new ResizeObserver(check) : null; if (node) observer?.observe(node); return () => observer?.disconnect(); }, [check]);
  return <div className="review-body" tabIndex={0} ref={ref} onScroll={check} aria-label="Review body">{request.body.kind === 'prerequisites' ? <>
    {request.body.value.checks.some(c => c.status === 'satisfied') && <button type="button" className="secondary" aria-expanded={satisfied} onClick={() => setSatisfied(v => !v)}>Satisfied prerequisites</button>}
    {request.body.value.checks.filter(c => c.status !== 'satisfied' || satisfied).map((c, i) => <article key={i}><h3>{c.prerequisite.type} · {c.status}</h3><p>{c.explanation}</p><ul>{c.needed_by.map((s, j) => <li key={j}>{s.description}</li>)}</ul><pre>{JSON.stringify(c.remediations, null, 2)}</pre></article>)}
    {request.body.value.advisories.map((a, i) => <pre key={i}>{JSON.stringify(a, null, 2)}</pre>)}{request.body.value.notes.map((n, i) => <p key={i}>{n}</p>)}
  </> : <pre>{request.body.value}</pre>}</div>;
}

export function DialogRenderer({ dialog, client, connection, readOnly = false }: { dialog: ShownDialog; client: DaemonClient; connection: FrontendConnection; readOnly?: boolean }) {
  const r = dialog.request;
  // Secret values live only in the uncontrolled password element. No React
  // state, retained draft, storage or payload logging ever receives them.
  const input = useRef<HTMLInputElement & HTMLTextAreaElement>(null);
  const [selected, setSelected] = useState(0);
  const [sent, setSent] = useState(false);
  const [error, setError] = useState('');
  const [reviewed, setReviewed] = useState(false);
  const markReviewed = useCallback(() => setReviewed(true), []);
  const disabled = readOnly || sent;
  const answer = useCallback((response: DialogResponse) => {
    // A countdown is a non-answering overlay (the engine publishes it as
    // Yolo/SlotYolo state): its controls send CancelCountdown/WorkflowRequest,
    // never a DialogResponse for an id the engine did not raise.
    if (readOnly || sent || r.kind === 'workflow_yolo_countdown') return;
    try {
      connection.send({ type: 'dialog_response', dialog_id: dialog.dialogId, response });
      if (input.current) input.current.value = '';
      setSent(true); setError('');
    } catch { if (input.current && r.kind === 'secret_input') input.current.value = ''; setError('Response was not sent. Reconnect and check the log.'); }
  }, [connection, dialog.dialogId, r.kind, readOnly, sent]);
  const autoAnswer = useRef(false);
  const mounted = useCallback(() => { if (autoAnswer.current || readOnly) return; autoAnswer.current = true; answer({ kind: 'yes' }); }, [answer, readOnly]);
  useEffect(() => {
    if (r.kind === 'terminal_restore' && !autoAnswer.current && !readOnly) { autoAnswer.current = true; answer({ kind: 'dismissed' }); }
  }, [r.kind, answer, readOnly]);
  function dismiss() {
    if (r.kind === 'workflow_yolo_countdown') { countdown(); return; }
    answer({ kind: 'dismissed' });
  }
  function countdown() { if (!disabled && r.kind === 'workflow_yolo_countdown') { try { connection.send({ type: 'cancel_countdown', tab_id: dialog.tabId, step_name: r.step_name }); } catch (e) { setError(errorText(e)); } } }
  function board() {
    if (disabled) return;
    if (r.kind === 'workflow_step_confirm') { workflow('open_control_board'); return; }
    if (r.kind === 'workflow_yolo_countdown') { try { connection.send({ type: 'workflow_request', tab_id: dialog.tabId, request: { request: 'open_control_board', step_name: r.step_name } }); } catch (e) { setError(errorText(e)); } }
  }
  const char = (value: string) => answer({ kind: 'char', value });
  const workflow = (value: WorkflowChoice) => answer({ kind: 'workflow', value });
  // Every label, and which choices are available, is the engine's
  // (WorkflowControlBoardState::choices); the web adds its keys and glyphs.
  const boardChoices = r.kind === 'workflow_control_board' ? r.choices : [];
  // A Layer 2 prompt's choices under its own keys, answered with the
  // prompt's own decision. The web holds no key or label of its own.
  const promptChoices: { key: string; label: string; send: () => void }[] =
    r.kind === 'mount_scope' ? r.prompt.choices.map(c => ({ key: c.key, label: c.label, send: () => answer({ kind: 'mount_scope', value: c.value }) })) : [];
  const offered: { key: string; label: string; send: () => void }[] = r.kind === 'custom' || r.kind === 'review' ? r.keys.map(([key, label]: KeyChoice) => ({ key, label, send: () => char(key) })) : promptChoices;
  function submit() {
    if (r.kind === 'text_input' || r.kind === 'multiline_input' || r.kind === 'secret_input') answer({ kind: r.kind === 'secret_input' ? 'secret' : 'text', value: input.current?.value ?? '' });
    if (r.kind === 'list_picker' || r.kind === 'kind_select') { const length = r.kind === 'list_picker' ? r.items.length : r.options.length; if (length) answer({ kind: 'index', value: selected }); }
    if (r.kind === 'workflow_step_confirm') workflow('launch_next');
    // Enter answers a request's own '\n' choice (a gated one only once the
    // body has been read); otherwise it takes a single-key Custom's one
    // action. A multi-key Custom without '\n' keeps requiring its letter.
    if (r.kind === 'custom' || r.kind === 'review') {
      if (r.keys.some(([key]) => key === '\n')) { if (r.kind !== 'review' || !r.gated_keys.includes('\n') || reviewed) char('\n'); }
      else if (r.kind === 'custom' && r.keys.length === 1 && r.keys[0]) char(r.keys[0][0]);
    }
  }
  useShortcuts(() => ({ context: 'dialog', opts: { dialog: dialogScope(r) } }), action => {
    if (r.kind === 'config_show' && (action.startsWith('nav.') || action === 'config.newEntry' || action === 'dialog.submit' || action === 'dialog.dismiss')) return false;
    if (action === 'dialog.dismiss') { if (r.kind === 'workflow_yolo_countdown' && !countdownOwnsEscape()) return false; dismiss(); return; }
    if (action === 'dialog.submit') { submit(); return; }
    if (action === 'dialog.yes') { answer({ kind: 'yes' }); return; }
    if (action === 'dialog.no') { answer({ kind: 'no' }); return; }
    if (action === 'workflow.control') { board(); return; }
    if (r.kind === 'workflow_control_board' && BOARD_CHOICE_ACTIONS.has(action)) { const choice = boardChoices.find(c => BOARD_ACTION[c.choice] === action); if (choice?.available) workflow(choice.choice); return; }
    if ((action === 'nav.up' || action === 'nav.down') && (r.kind === 'list_picker' || r.kind === 'kind_select')) { const length = r.kind === 'list_picker' ? r.items.length : r.options.length; setSelected(i => Math.max(0, Math.min(length - 1, i + (action === 'nav.up' ? -1 : 1)))); return; }
    return false;
  });
  let title = 'title' in r ? r.title : r.kind.replaceAll('_', ' ');
  let content: ReactNode;
  const cancel = <button type="button" className="secondary" disabled={disabled} onClick={dismiss}>Cancel</button>;
  switch (r.kind) {
    case 'yes_no': content = <><p className="prose">{r.body}</p><div className="actions"><button disabled={disabled} onClick={() => answer({ kind: 'yes' })}>Yes</button><button disabled={disabled} className="secondary" onClick={() => answer({ kind: 'no' })}>No</button></div></>; break;
    case 'text_input': case 'multiline_input': case 'secret_input': content = <form onSubmit={e => { e.preventDefault(); submit(); }}><label>{r.prompt}{r.kind === 'multiline_input' ? <textarea ref={input} defaultValue={r.default_text ?? ''} disabled={disabled} aria-label={r.prompt} /> : <input ref={input} type={r.kind === 'secret_input' ? 'password' : 'text'} autoComplete="off" defaultValue={r.kind === 'text_input' ? r.default_text ?? '' : ''} disabled={disabled} aria-label={r.prompt} />}</label><div className="actions">{cancel}<button disabled={disabled}>{r.kind === 'multiline_input' ? 'Submit' : 'OK'}</button></div></form>; break;
    case 'list_picker': case 'kind_select': { const items = r.kind === 'list_picker' ? r.items : r.options.map(o => o[1]); content = <><VirtualList label="Choices" activeIndex={selected} items={items} render={(item, i) => <button className="secondary choice" aria-pressed={selected === i} onClick={() => setSelected(i)}>{item}</button>} /><div className="actions">{cancel}<button disabled={disabled || !items.length} onClick={submit}>Select</button></div></>; break; }
    case 'mount_scope': title = r.prompt.title; content = <><p className="prose">{r.prompt.body}</p><div className="actions">{promptChoices.map((c, i) => <button className={i === 0 ? '' : 'secondary'} key={c.key} disabled={disabled} onClick={c.send}>{c.label}</button>)}</div></>; break;
    case 'custom': content = <><p className="prose">{r.body}</p><div className="actions">{r.keys.map(([key, label], i) => <button className={i === 0 ? '' : 'secondary'} key={key} disabled={disabled} onClick={() => char(key)}>{label}</button>)}{!dismissIsChoice(r) && <button type="button" className="secondary" disabled={disabled} onClick={dismiss}>{r.dismiss_label}</button>}</div></>; break;
    case 'review': content = <><ReviewBody request={r} onEnd={markReviewed} />{!reviewed && r.gated_keys.length > 0 && <p className="hint">Scroll to the end to continue.</p>}<p>{r.note}</p><div className="actions"><button className="secondary danger" disabled={disabled} onClick={() => answer({ kind: 'interrupted' })}>Stop</button>{!dismissIsChoice(r) && <button className="secondary" disabled={disabled} onClick={dismiss}>{r.dismiss_label}</button>}{r.keys.map(([key, label], i) => <button className={i === 0 ? '' : 'secondary'} key={key} disabled={disabled || (r.gated_keys.includes(key) && !reviewed)} onClick={() => char(key)}>{label}</button>)}</div></>; break;
    case 'config_show': title = 'Configuration'; content = <ConfigEditor request={r} answer={answer} disabled={disabled} />; break;
    case 'workflow_control_board': title = r.title; content = <><p>Step: {r.step_name}</p><p>Focused step: {r.focused_step_name} · {r.parallel_peers_running}/{r.parallel_peer_count} peers running{r.in_parallel_group ? ' · parallel group' : ''}</p>{r.status_line && <p role="status">{r.status_line}</p>}{r.failure_lines.map((line, i) => <p role={r.failed ? 'alert' : 'status'} key={i}>{line}</p>)}<div className="board-actions">{boardChoices.map(c => { const danger = DANGER_CHOICES.has(c.choice); const glyph = BOARD_GLYPH[c.choice]; return <div className={danger ? 'board-danger' : ''} key={c.choice}><button className={danger ? 'secondary danger' : c.choice === 'launch_next' ? '' : 'secondary'} disabled={disabled || !c.available} onClick={() => workflow(c.choice)}>{glyph ? `${glyph} ${c.label}` : c.label}</button>{c.unavailable_reason && <p className="hint">{c.unavailable_reason}</p>}</div>; })}</div>{r.can_dismiss && <button className="secondary" disabled={disabled} onClick={dismiss}>{r.dismiss_label}</button>}</>; break;
    case 'workflow_step_confirm': title = r.title; content = <><p>{r.question}</p><div className="actions"><button className="secondary" disabled={disabled} onClick={dismiss}>{r.dismiss_label}</button>{[...r.choices].reverse().map(c => <button className={c.choice === 'launch_next' ? '' : 'secondary'} key={c.choice} disabled={disabled || !c.available} onClick={() => workflow(c.choice)}>{c.label}</button>)}</div></>; break;
    case 'workflow_yolo_countdown': title = countdownPresentation(r.countdown_kind, r.remaining_secs).title; content = <><p>Step: {r.step_name}</p><p>{countdownPresentation(r.countdown_kind, r.remaining_secs).label}</p><div className="actions"><button disabled={disabled} onClick={countdown}>Cancel countdown</button><button className="secondary" disabled={disabled} onClick={board}>Workflow</button></div></>; break;
    case 'terminal_release': content = r.terminal_id ? <TerminalPanel client={client} terminalId={r.terminal_id} title={r.title} readOnly={readOnly} onMounted={mounted} /> : <><p>Waiting for the engine terminal.</p><button disabled={disabled} onClick={() => answer({ kind: 'yes' })}>Continue</button></>; break;
    case 'terminal_restore': title = 'Restoring workspace'; content = <p role="status">Restoring workspace…</p>; break;
  }
  return <Modal title={title}><div className={`dialog-content dialog-${r.kind}`} onKeyDown={event => {
    if (event.ctrlKey || event.altKey || event.metaKey || isTextInput(event.target) || disabled) return;
    // Prompt keys are case-sensitive, as in the TUI and the CLI.
    const key = event.key; const choice = offered.find(c => c.key === key);
    if (choice && (r.kind !== 'review' || !r.gated_keys.includes(key) || reviewed)) { choice.send(); event.preventDefault(); }
  }}>{readOnly && <p>Read only: answers belong to the primary frontend.</p>}{error && <p role="alert">{error}</p>}{sent && <p role="status">Waiting for the engine to confirm the answer…</p>}{content}</div></Modal>;
}
