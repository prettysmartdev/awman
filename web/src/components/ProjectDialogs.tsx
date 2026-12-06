'use client';
import { useMemo, useState } from 'react';
import type { FrontendConnection } from '@/lib/client/frontendSocket';
import type { ProjectDraft, ProjectIssue, ProjectPreview, ProjectResponseWire, ProjectViewWire } from '@/lib/client/types';
import { withRemediation } from '@/lib/client/remediation';
import { Modal, errorText } from './ui';

const blank = (): ProjectDraft => ({ name: '', repos: [{ source: { kind: 'local', path: '' } }], primary: 0, setup_source: 'primaryRepo' });

/** The daemon validates, previews, and creates projects; this component only holds the unsaved form. */
export function ProjectCreateDialog({ connection, readOnly, close, created }: { connection: FrontendConnection; readOnly: boolean; close: () => void; created: (project: ProjectViewWire, audit: boolean) => void }) {
  const [draft, setDraft] = useState<ProjectDraft>(blank);
  const [preview, setPreview] = useState<ProjectPreview | null>(null);
  const [issues, setIssues] = useState<ProjectIssue[]>([]);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<{ project: ProjectViewWire; audit: boolean } | null>(null);
  const updateRepo = (index: number, path: string) => { setPreview(null); setDraft(d => ({ ...d, repos: d.repos.map((repo, i) => i === index ? { ...repo, source: { kind: 'local', path } } : repo) })); };
  const response = async (op: 'validate' | 'create'): Promise<ProjectResponseWire> => connection.projectRequest({ op, draft });
  async function validate() {
    setBusy(true); setError(''); setIssues([]);
    try {
      const r = await response('validate');
      if (r.kind !== 'validation') throw new Error('The daemon returned an unexpected project validation response.');
      setPreview(r.validation.preview); setIssues(r.validation.issues);
      if (!r.validation.ok) setError('Review the project details and correct the reported issues.');
    } catch (e) { setError(errorText(e)); }
    finally { setBusy(false); }
  }
  async function create() {
    setBusy(true); setError(''); setIssues([]);
    try {
      const r = await response('create');
      if (r.kind !== 'project') throw new Error('The daemon returned an unexpected project creation response.');
      setResult({ project: r.project, audit: r.next.includes('refresh_audit') });
    } catch (e) {
      const detail = e as Error & { issues?: ProjectIssue[] };
      setError(errorText(e)); setIssues(detail.issues ?? []);
    } finally { setBusy(false); }
  }
  const canPreview = useMemo(() => !!draft.name.trim() && draft.repos.every(r => r.source.kind === 'local' && !!r.source.path.trim()), [draft]);
  if (result) return <Modal title="Project created"><p>The project is ready. Existing tabs stayed in their current project.</p><div className="actions"><button onClick={() => created(result.project, false)}>Open first tab</button>{result.audit && <button className="secondary" onClick={() => created(result.project, true)}>Open first tab and run Dockerfile refresh agent</button>}<button className="secondary" onClick={close}>Done</button></div></Modal>;
  return <Modal title="Create project" onDismiss={close} initialFocus="input[name=project-name]">
    <div className="project-wizard">
      <label>Project name<input name="project-name" value={draft.name} disabled={busy || readOnly} onChange={e => { setPreview(null); setDraft(d => ({ ...d, name: e.target.value })); }} /></label>
      <fieldset disabled={busy || readOnly}><legend>Repository bindings</legend>{draft.repos.map((repo, i) => <div className="project-repo" key={i}>
        <label>Repository path {i + 1}<input value={repo.source.kind === 'local' ? repo.source.path : ''} placeholder="/path/to/repository" onChange={e => updateRepo(i, e.target.value)} /></label>
        <label>Slug<input aria-label={`Slug for repository ${i + 1}`} value={repo.slug ?? ''} placeholder="Suggested from folder name" onChange={e => { setPreview(null); setDraft(d => ({ ...d, repos: d.repos.map((r, n) => n === i ? { ...r, slug: e.target.value || undefined } : r) })); }} /></label>
        <label>Mount scope<select aria-label={`Mount scope for repository ${i + 1}`} value={repo.mount_scope ?? ''} onChange={e => { setPreview(null); setDraft(d => ({ ...d, repos: d.repos.map((r, n) => n === i ? { ...r, mount_scope: (e.target.value || undefined) as 'gitRoot' | 'directory' | undefined } : r) })); }}><option value="">Detect automatically</option><option value="gitRoot">Git repository root</option><option value="directory">This directory only</option></select></label>
        {draft.repos.length > 1 && <label>Primary repository<input type="radio" name="project-primary" checked={draft.primary === i} onChange={() => { setPreview(null); setDraft(d => ({ ...d, primary: i })); }} /></label>}
        {draft.repos.length > 1 && <button className="secondary" type="button" onClick={() => { setPreview(null); setDraft(d => ({ ...d, repos: d.repos.filter((_, n) => n !== i), primary: Math.max(0, d.primary > i ? d.primary - 1 : d.primary === i ? 0 : d.primary) })); }}>Remove repository {i + 1}</button>}
      </div>)}<button className="secondary" type="button" onClick={() => { setPreview(null); setDraft(d => ({ ...d, repos: [...d.repos, { source: { kind: 'local', path: '' } }] })); }}>Add repository</button></fieldset>
      <fieldset disabled={busy || readOnly}><legend>Setup source</legend><label><input type="radio" name="setup-source" checked={draft.setup_source === 'primaryRepo'} onChange={() => { setDraft(d => ({ ...d, setup_source: 'primaryRepo' })); setPreview(null); }} />Use primary repo</label><label><input type="radio" name="setup-source" checked={draft.setup_source === 'project'} onChange={() => { setDraft(d => ({ ...d, setup_source: 'project' })); setPreview(null); }} />Create/use project-owned setup</label></fieldset>
      {preview && <section aria-label="Project preview"><h3>Preview</h3><p>Setup: {preview.setup_source === 'project' ? 'project-owned' : 'primary repo'} · {preview.setup_origin}</p><p>Project files: {preview.project_dir}</p><ul>{preview.repos.map(repo => <li key={repo.slug}>{repo.slug}: {repo.root} → {repo.guest_path} ({repo.mount_scope}{repo.is_primary ? ', primary' : ''})</li>)}</ul><h4>Requirements for selected setup</h4><p>Config: {preview.requirements.missing_config ? 'missing' : 'available'} · Base Dockerfile: {preview.requirements.missing_project_dockerfile ? 'missing' : preview.requirements.project_dockerfile} · Agent Dockerfiles missing: {preview.requirements.missing_agent_dockerfiles.join(', ') || 'none'}{preview.requirements.unwritable ? ' · setup folder is not writable' : ''}{preview.requirements.symlinked_entries.length ? ` · symlinked entries: ${preview.requirements.symlinked_entries.join(', ')}` : ''}</p>{preview.offer_project_setup && <p>The primary repo is missing setup resources; project-owned setup is available.</p>}</section>}
      {issues.length > 0 && <ul role="alert">{issues.map((issue, i) => <li key={i}><strong>{issue.field.field === 'repo' || issue.field.field === 'slug' ? `Repository ${(issue.field.index ?? 0) + 1}` : issue.field.field === 'setup_source' ? 'Setup source' : issue.field.field === 'primary' ? 'Primary repository' : issue.field.field === 'name' ? 'Project name' : 'Project'}:</strong> {withRemediation(issue.message, issue.code)}</li>)}</ul>}{error && <p role="alert">{error}</p>}{busy && <p role="status">Checking with the daemon…</p>}
      <div className="actions"><button disabled={readOnly || busy || !canPreview} onClick={() => void validate()}>Validate and preview</button><button disabled={readOnly || busy || !preview || issues.length > 0} onClick={() => void create()}>Create project</button><button className="secondary" onClick={close}>Cancel</button></div>
    </div>
  </Modal>;
}
