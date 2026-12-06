'use client';
import { useEffect, useRef, useState } from 'react';
import { withRemediation } from '@/lib/client/remediation';
import type { FrontendConnection } from '@/lib/client/frontendSocket';
import type { CandidateMetadata, CandidatePrimary, CandidateRepo, ProjectActionProjection, ProjectEditorBaseline, ProjectEditorCandidate, ProjectEditorIssue, ProjectEditorPreview, ProjectManagementAction, ProjectMountScope, ProjectSetupSource } from '@/lib/client/types';
import { Modal, errorText } from './ui';

export const projectAction = (projection: ProjectActionProjection | undefined, action: ProjectManagementAction) => projection?.actions.find(a => a.action === action);
export const projectActionAvailable = (projection: ProjectActionProjection | undefined, action: ProjectManagementAction) => {
  const state = projectAction(projection, action);
  return !!state && state.unavailable == null;
};
const candidateOf = (base: ProjectEditorBaseline): ProjectEditorCandidate => ({ opening_revision: base.revision, config: [], metadata: {
  name: base.name, repos: base.repos.map(r => ({ kind: 'existing', id: r.id })), primary: { kind: 'existing', value: base.primary }, setup_source: base.setup_source,
} });
const setupLabel = (source: ProjectSetupSource) => source === 'project' ? 'Project-owned setup' : 'Primary repository';
const scopeLabel = (scope: ProjectMountScope) => scope === 'directory' ? 'This directory only' : 'Git repository root';

function CurrentDetails({ baseline }: { baseline: ProjectEditorBaseline }) {
  return <div className="project-current"><p><strong>{baseline.name}</strong> · {setupLabel(baseline.setup_source)}</p><ul>{baseline.repos.map(repo => <li key={repo.id}><strong>{repo.slug}{repo.is_primary ? ' · primary' : ''}</strong><code>{repo.source}</code><span>{scopeLabel(repo.mount_scope)} → {repo.guest_path}</span></li>)}</ul></div>;
}
function Guidance({ actions }: { actions: ProjectActionProjection }) {
  // These operations have no browser controls or request handlers, even on an owner-attached instance.
  return <aside className="project-guidance" aria-label="Owner shell guidance"><h3>Manage from the owner shell</h3>{(['edit_config', 'approve', 'delete'] as const).map(action => {
    const state = projectAction(actions, action);
    return state?.hint ? <p key={action}>{state.hint}</p> : null;
  })}</aside>;
}

/** Only holds a draft and presents server decisions. Never writes configuration or performs owner operations. */
export function ProjectEditor({ connection, projectId, readOnly, close }: { connection: FrontendConnection; projectId: string; readOnly: boolean; close: () => void }) {
  const [baseline, setBaseline] = useState<ProjectEditorBaseline | null>(null);
  const [error, setError] = useState('');
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    let live = true;
    void connection.projectRequest({ op: 'editor_open', project_id: projectId }).then(response => {
      if (response.kind !== 'editor' || response.baseline.project_id !== projectId) throw new Error('The project details response did not match this project.');
      if (live) { setBaseline(response.baseline); setError(''); }
    }).catch(e => { if (live) setError(errorText(e)); });
    return () => { live = false; };
  }, [connection, projectId, retry]);
  return baseline ? <MetadataForm connection={connection} baseline={baseline} readOnly={readOnly} close={close} />
    : <Modal title="Project details" onDismiss={close}>{error ? <><p role="alert">{error}</p><button onClick={() => { setError(''); setRetry(n => n + 1); }}>Try again</button></> : <p role="status">Loading project details…</p>}</Modal>;
}

function MetadataForm({ connection, baseline: opening, readOnly, close }: { connection: FrontendConnection; baseline: ProjectEditorBaseline; readOnly: boolean; close: () => void }) {
  const [baseline, setBaseline] = useState(opening);
  const [draft, setDraft] = useState(() => candidateOf(opening));
  const [latest, setLatest] = useState<ProjectEditorBaseline | null>(null);
  const [refreshRequired, setRefreshRequired] = useState(false);
  const [preview, setPreview] = useState<ProjectEditorPreview | null>(null);
  const [issues, setIssues] = useState<ProjectEditorIssue[]>([]);
  const [error, setError] = useState('');
  const [status, setStatus] = useState('');
  const [busy, setBusy] = useState(false);
  const [discard, setDiscard] = useState(false);
  const pending = useRef(false);
  const form = useRef<HTMLFormElement>(null);
  const summary = useRef<HTMLDivElement>(null);
  const discardBack = useRef<HTMLElement | null>(null);
  const dirty = JSON.stringify(draft) !== JSON.stringify(candidateOf(baseline));
  const actions = latest?.actions ?? baseline.actions;
  const editable = !readOnly && !(latest ?? baseline).read_only && projectActionAvailable(actions, 'edit_metadata');
  useEffect(() => { form.current?.querySelector<HTMLElement>('input:not(:disabled)')?.focus(); }, []);
  useEffect(() => {
    if (error || issues.length) summary.current?.focus();
  }, [error, issues]);
  const fieldIssues = (field: string, at?: number) => issues.filter(i => i.field.field === field && (at === undefined || ('at' in i.field && i.field.at === at)));
  const fieldError = (field: string, at?: number) => {
    const found = fieldIssues(field, at);
    return found.length ? <div className="project-field-error" id={`project-error-${field}${at ?? ''}`}>{found.map((issue, i) => <p key={i}>{withRemediation(issue.message, issue.code)}</p>)}</div> : null;
  };
  const errorProps = (field: string, at?: number) => fieldIssues(field, at).length ? { 'aria-invalid': true as const, 'aria-describedby': `project-error-${field}${at ?? ''}` } : {};
  function change(next: Partial<CandidateMetadata>) {
    setDraft(d => ({ ...d, metadata: { ...d.metadata, ...next } })); setPreview(null); setStatus('');
  }
  function updateRepo(index: number, repo: CandidateRepo) { change({ repos: draft.metadata.repos.map((r, i) => i === index ? repo : r) }); }
  function removeRepo(index: number) {
    // Removing the chosen primary leaves none chosen (never an invented index);
    // Layer 2 reports it as a field issue until the user picks another.
    const current = draft.metadata.primary;
    const removed = draft.metadata.repos[index];
    let primary: CandidatePrimary = current;
    if (current.kind === 'index') primary = current.value === index ? { kind: 'unselected' } : { kind: 'index', value: current.value > index ? current.value - 1 : current.value };
    else if (current.kind === 'existing' && removed?.kind === 'existing' && removed.id === current.value) primary = { kind: 'unselected' };
    change({ repos: draft.metadata.repos.filter((_, i) => i !== index), primary });
    requestAnimationFrame(() => form.current?.querySelector<HTMLButtonElement>('[data-add-repo]')?.focus());
  }
  function dismiss() {
    if (pending.current) return;
    if (dirty && !discard) { discardBack.current = document.activeElement instanceof HTMLElement ? document.activeElement : null; setDiscard(true); }
    else if (discard) keepEditing();
    else close();
  }
  function keepEditing() { setDiscard(false); requestAnimationFrame(() => discardBack.current?.focus()); }
  async function freshBaseline() {
    const response = await connection.projectRequest({ op: 'editor_open', project_id: baseline.project_id });
    if (response.kind !== 'editor' || response.baseline.project_id !== baseline.project_id) throw new Error('Could not refresh this project.');
    setLatest(response.baseline);
  }
  async function submit(op: 'editor_preview' | 'editor_save', candidate = draft) {
    if (!editable || pending.current || (refreshRequired && !latest) || (latest && candidate.opening_revision !== latest.revision)) return;
    pending.current = true; setBusy(true); setError(''); setIssues([]); setStatus(op === 'editor_save' ? 'Saving project metadata…' : 'Checking project metadata…');
    try {
      // Browser candidates always carry an empty config list, regardless of baseline visibility.
      const response = await connection.projectRequest({ op, project_id: baseline.project_id, candidate: { ...candidate, config: [] } });
      if (response.kind === 'editor_preview' && op === 'editor_preview') {
        setPreview(response.preview); setIssues(response.preview.issues);
        setStatus(response.preview.ok ? 'Changes are ready to save.' : 'Changes need your attention. Your input is retained.');
        if (response.preview.baseline_revision !== candidate.opening_revision) { setRefreshRequired(true); await freshBaseline(); }
      } else if (response.kind === 'editor_save' && op === 'editor_save') {
        if (response.result.outcome === 'saved') {
          if (response.result.baseline.project_id !== baseline.project_id) throw new Error('The saved project response did not match this project.');
          setBaseline(response.result.baseline); setDraft(candidateOf(response.result.baseline)); setLatest(null); setRefreshRequired(false); setPreview(null); setStatus('Project metadata saved.');
        } else {
          setIssues(response.result.issues); setPreview(null); setStatus('Nothing was saved. Your input is retained.');
          if (response.result.baseline?.project_id === baseline.project_id) { if (response.result.baseline.revision !== candidate.opening_revision) { setLatest(response.result.baseline); setRefreshRequired(true); } else setBaseline(response.result.baseline); }
          else { setRefreshRequired(true); await freshBaseline(); }
        }
      } else throw new Error('The daemon returned an unexpected project editor response.');
    } catch (e) { setError(errorText(e)); setStatus('Your input is retained.'); }
    finally { pending.current = false; setBusy(false); }
  }
  async function refreshLatest() {
    if (pending.current) return;
    pending.current = true; setBusy(true); setError(''); setStatus('Loading latest project details…');
    try { await freshBaseline(); setStatus('Latest project details loaded. Compare them with your retained draft.'); }
    catch (e) { setError(errorText(e)); setStatus('Your input is retained.'); }
    finally { pending.current = false; setBusy(false); }
  }
  async function reviewLatest() {
    if (!latest || !editable) return;
    // This explicit review updates only the revision. The full retained candidate is reauthorized by the server.
    const candidate = { ...draft, opening_revision: latest.revision };
    setBaseline(latest); setLatest(null); setRefreshRequired(false); setDraft(candidate);
    await submit('editor_preview', candidate);
  }
  const dismissRef = useRef<HTMLButtonElement>(null);
  useEffect(() => { if (discard) dismissRef.current?.focus(); }, [discard]);
  return <Modal title="Project details" onDismiss={dismiss}>
    <form ref={form} className="project-editor" onSubmit={event => { event.preventDefault(); void submit('editor_save'); }} aria-busy={busy}>
      <p className="hint">Changes stay in this draft until you save metadata.</p>
      <p role="status" aria-live="polite" aria-atomic="true">{status}</p>
      <div ref={summary} tabIndex={-1} className="project-error-summary" role={error || issues.length ? 'alert' : undefined} aria-label={error || issues.length ? 'Project errors' : undefined}>
        {error && <p>{error}</p>}{issues.length > 0 && <><p>Nothing was saved. Review the reported issues.</p><ul>{issues.map((issue, i) => <li key={i}><strong>{issue.field.field === 'repo' ? `Repository ${issue.field.at + 1}` : issue.field.field.replaceAll('_', ' ')}:</strong> {withRemediation(issue.message, issue.code)}</li>)}</ul></>}
      </div>
      {projectAction(actions, 'edit_metadata')?.hint && <p className="project-guidance">{projectAction(actions, 'edit_metadata')?.hint}</p>}
      {discard && <section className="project-discard" aria-label="Unsaved project changes"><h3>Discard unsaved changes?</h3><p>Your metadata edits have not been saved.</p><div className="actions"><button type="button" ref={dismissRef} onClick={keepEditing}>Keep editing</button><button className="secondary danger" type="button" onClick={close}>Discard changes</button></div></section>}<div className="project-editor-fields" hidden={discard}>
        <fieldset disabled={!editable || busy}><legend>Project metadata</legend>
          <label htmlFor="project-edit-name">Project name</label><input id="project-edit-name" name="project-name" value={draft.metadata.name} onChange={e => change({ name: e.target.value })} {...errorProps('name')} />{fieldError('name')}
          <label htmlFor="project-edit-setup">Setup source</label><select id="project-edit-setup" value={draft.metadata.setup_source} onChange={e => change({ setup_source: e.target.value as ProjectSetupSource })} {...errorProps('setup_source')}><option value="primaryRepo">Primary repository</option><option value="project">Project-owned setup</option></select>{fieldError('setup_source')}
        </fieldset>
        <fieldset disabled={!editable || busy}><legend>Repository bindings</legend><p className="hint">To move an existing root, remove its binding and add the new root. All resulting bindings are checked when saving.</p>
          {draft.metadata.repos.map((repo, i) => {
            const existing = repo.kind === 'existing' ? baseline.repos.find(r => r.id === repo.id) : null;
            const isPrimary = draft.metadata.primary.kind === 'existing' ? repo.kind === 'existing' && repo.id === draft.metadata.primary.value : draft.metadata.primary.kind === 'index' && draft.metadata.primary.value === i;
            return <div className="project-edit-repo" key={repo.kind === 'existing' ? repo.id : `new-${i}`} role="group" aria-label={`Repository ${i + 1}`} {...errorProps('repo', i)}>
              <h3>{existing?.slug ?? `New repository ${i + 1}`}</h3>
              {repo.kind === 'existing' ? <><code>{existing?.source ?? repo.id}</code><p className="hint">{existing?.guest_path}</p></> : <>
                <label>Source type<select value={repo.repo.source.kind} onChange={e => updateRepo(i, { ...repo, repo: { ...repo.repo, source: e.target.value === 'local' ? { kind: 'local', path: '' } : { kind: 'remote', repo_url: '' } } })}><option value="local">Local path</option><option value="remote">Remote repository</option></select></label>
                <label>{repo.repo.source.kind === 'local' ? 'Repository path' : 'Repository URL'}<input value={repo.repo.source.kind === 'local' ? repo.repo.source.path : repo.repo.source.repo_url} onChange={e => updateRepo(i, { ...repo, repo: { ...repo.repo, source: repo.repo.source.kind === 'local' ? { kind: 'local', path: e.target.value } : { ...repo.repo.source, repo_url: e.target.value } } })} {...errorProps('repo', i)} /></label>
                {repo.repo.source.kind === 'remote' && <label>Branch (optional)<input value={repo.repo.source.branch ?? ''} onChange={e => { if (repo.repo.source.kind === 'remote') updateRepo(i, { ...repo, repo: { ...repo.repo, source: { ...repo.repo.source, branch: e.target.value || undefined } } }); }} /></label>}
                <label>Slug (optional)<input value={repo.repo.slug ?? ''} onChange={e => updateRepo(i, { ...repo, repo: { ...repo.repo, slug: e.target.value || undefined } })} /></label>
              </>}
              <label>Mount scope<select value={repo.kind === 'existing' ? repo.mount_scope ?? existing?.mount_scope ?? '' : repo.repo.mount_scope ?? ''} onChange={e => updateRepo(i, repo.kind === 'existing' ? { ...repo, mount_scope: e.target.value as ProjectMountScope } : { ...repo, repo: { ...repo.repo, mount_scope: (e.target.value || undefined) as ProjectMountScope | undefined } })}>{repo.kind === 'new' && <option value="">Detect automatically</option>}<option value="gitRoot">Git repository root</option><option value="directory">This directory only</option></select></label>
              <div className="project-binding-actions"><label><input type="radio" name="editor-primary" checked={isPrimary} onChange={() => change({ primary: repo.kind === 'existing' ? { kind: 'existing', value: repo.id } : { kind: 'index', value: i } })} {...errorProps('primary')} />Primary repository {i + 1}</label>{editable && <button className="secondary" type="button" onClick={() => removeRepo(i)}>Remove binding {i + 1}</button>}</div>
              {fieldError('repo', i)}
            </div>;
          })}
          {fieldError('primary')}{editable && <button className="secondary" type="button" data-add-repo onClick={() => change({ repos: [...draft.metadata.repos, { kind: 'new', repo: { source: { kind: 'local', path: '' } } }] })}>Add repository</button>}
        </fieldset>
        {(!editable || (refreshRequired && !latest)) && <button type="button" className="secondary" disabled={busy} onClick={() => void refreshLatest()}>Refresh latest project details</button>}
        {latest && <section className="project-latest" aria-label="Latest project details"><h3>Review current project before retrying</h3><p>Your draft is retained. Compare it with the latest project below. Continuing will validate the whole draft against the current revision.</p><CurrentDetails baseline={latest} />{editable && <button className="secondary" type="button" disabled={busy} onClick={() => void reviewLatest()}>Keep draft and review against latest</button>}</section>}
        {preview && <section className="project-preview" aria-label="Metadata change preview"><h3>Change preview</h3><ul>{preview.metadata_changes.map((change, i) => <li key={i}><strong>{change.label}:</strong> {change.from ?? 'Not set'} → {change.to ?? 'Not set'}</li>)}</ul><h3>Affected bindings</h3><ul>{preview.affected_bindings.map((binding, i) => <li key={i}>{binding.slug} · {binding.effect}<code>{binding.source}</code>{scopeLabel(binding.mount_scope)} → {binding.guest_path}</li>)}</ul></section>}
        <Guidance actions={actions} />
        <div className="actions project-save-actions">{editable && <><button type="submit" disabled={busy || !!latest || refreshRequired || !dirty}>Save metadata</button><button className="secondary" type="button" disabled={busy || !!latest || refreshRequired} onClick={() => void submit('editor_preview')}>Preview changes</button></>}<button className="secondary" type="button" disabled={busy} onClick={dismiss}>{dirty ? 'Cancel' : 'Done'}</button></div>
      </div>
    </form>
  </Modal>;
}
