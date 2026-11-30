// @vitest-environment jsdom
import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { ProjectCreateDialog } from '@/components/ProjectDialogs';

const project = { id: '11111111-2222-4333-8444-555555555555', name: 'Payments', dir_name: 'payments', project_dir: '/home/user/.awman/projects/payments', status: { state: 'ready' as const }, revision: 'r1', setup_source: 'project' as const, primary_repo_id: 'aaaa', repos: [] };
const preview = { dir_name: 'payments', project_dir: project.project_dir, repos: [{ slug: 'api', root: '/work/api', mount_scope: 'gitRoot' as const, guest_path: '/workspace/repos/api', is_git: true, is_primary: true }], setup_source: 'project' as const, setup_origin: project.project_dir, requirements: { missing_config: false, missing_project_dockerfile: true, project_dockerfile: 'Dockerfile.dev', missing_agent_dockerfiles: [], unwritable: false, symlinked_entries: [] }, offer_project_setup: false, offer_refresh_audit: true };
const draft = (setup_source: 'primaryRepo' | 'project') => ({ name: 'Payments', repos: [{ source: { kind: 'local', path: '/work/api' } }], primary: 0, setup_source });

/** Fill the wizard, choose a setup source, validate, then create. */
async function createWith(source: 'primaryRepo' | 'project', next: string[]) {
  const projectRequest = vi.fn()
    .mockResolvedValueOnce({ kind: 'validation', validation: { ok: true, issues: [], preview: { ...preview, setup_source: source } } })
    .mockResolvedValueOnce({ kind: 'project', project: { ...project, setup_source: source }, next });
  const created = vi.fn(); const close = vi.fn();
  render(<ProjectCreateDialog connection={{ projectRequest } as never} readOnly={false} close={close} created={created} />);
  fireEvent.change(screen.getByRole('textbox', { name: 'Project name' }), { target: { value: 'Payments' } });
  fireEvent.change(screen.getByRole('textbox', { name: 'Repository path 1' }), { target: { value: '/work/api' } });
  const primary = screen.getByRole('radio', { name: 'Use primary repo' }) as HTMLInputElement;
  const owned = screen.getByRole('radio', { name: 'Create/use project-owned setup' }) as HTMLInputElement;
  expect(primary.checked).toBe(true);
  if (source === 'project') fireEvent.click(owned);
  else { fireEvent.click(owned); fireEvent.click(primary); }
  expect((source === 'project' ? owned : primary).checked).toBe(true);
  fireEvent.click(screen.getByRole('button', { name: 'Validate and preview' }));
  await screen.findByText(/Project files:/);
  expect(projectRequest).toHaveBeenLastCalledWith({ op: 'validate', draft: draft(source) });
  fireEvent.click(screen.getByRole('button', { name: 'Create project' }));
  await screen.findByRole('dialog', { name: 'Project created' });
  expect(projectRequest).toHaveBeenLastCalledWith({ op: 'create', draft: draft(source) });
  return { created, close, project: { ...project, setup_source: source } };
}

describe('project creation wizard', () => {
  it('validates the daemon preview, offers project setup audit and retains input after a stale failure', async () => {
    const projectRequest = vi.fn()
      .mockResolvedValueOnce({ kind: 'validation', validation: { ok: true, issues: [], preview } })
      .mockRejectedValueOnce(Object.assign(new Error('Project changed elsewhere; reload and review it.'), { code: 'project_revision_conflict' }));
    const connection = { projectRequest } as never;
    const created = vi.fn();
    render(<ProjectCreateDialog connection={connection} readOnly={false} close={vi.fn()} created={created} />);
    fireEvent.change(screen.getByRole('textbox', { name: 'Project name' }), { target: { value: 'Payments' } });
    fireEvent.change(screen.getByRole('textbox', { name: 'Repository path 1' }), { target: { value: '/work/api' } });
    fireEvent.click(screen.getByRole('radio', { name: 'Create/use project-owned setup' }));
    fireEvent.click(screen.getByRole('button', { name: 'Validate and preview' }));
    await screen.findByText(/Project files:/);
    expect(projectRequest).toHaveBeenLastCalledWith({ op: 'validate', draft: draft('project') });
    fireEvent.click(screen.getByRole('button', { name: 'Create project' }));
    await screen.findByRole('alert');
    expect((screen.getByRole('textbox', { name: 'Project name' }) as HTMLInputElement).value).toBe('Payments');
    expect(screen.getByRole('textbox', { name: 'Repository path 1' })).toHaveProperty('value', '/work/api');
    expect(created).not.toHaveBeenCalled();
  });

  it('project-owned creation accepts the refresh offer and asks for the refresh agent', async () => {
    const { created, project } = await createWith('project', ['first_tab', 'refresh_audit']);
    fireEvent.click(screen.getByRole('button', { name: 'Open first tab and run Dockerfile refresh agent' }));
    expect(created).toHaveBeenCalledExactlyOnceWith(project, true);
  });

  it('project-owned creation can decline the refresh offer and open a plain first tab', async () => {
    const { created, project } = await createWith('project', ['first_tab', 'refresh_audit']);
    expect(screen.getByRole('button', { name: /refresh agent/ })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Open first tab' }));
    expect(created).toHaveBeenCalledExactlyOnceWith(project, false);
  });

  it('project-owned creation can finish without opening a tab', async () => {
    const { created, close } = await createWith('project', ['first_tab', 'refresh_audit']);
    fireEvent.click(screen.getByRole('button', { name: 'Done' }));
    expect(close).toHaveBeenCalledOnce();
    expect(created).not.toHaveBeenCalled();
  });

  it('primary-repo creation offers no refresh agent', async () => {
    const { created, project } = await createWith('primaryRepo', ['first_tab']);
    expect(screen.queryByRole('button', { name: /refresh agent/ })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Open first tab' }));
    expect(created).toHaveBeenCalledExactlyOnceWith(project, false);
  });
});
