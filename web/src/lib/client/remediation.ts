// The web app's wording of what to do about a refused project operation.
// Engine messages state the problem and interface-neutral advice; the steps
// that name places in a particular frontend live with that frontend, keyed by
// the error's stable code.

const projectSteps: Record<string, string> = {
  project_not_found: 'Reload the project list and choose an existing project.',
  project_owner_only: 'Ask the owner to open Project settings in awman on the machine that owns the project.',
  project_name_conflict: 'Or change the project name here.',
  project_binding_duplicate: 'Remove the duplicate repository here.',
  project_no_bindings: 'Or use Add repository here.',
  project_setup_not_project_owned: 'Or choose project-owned setup as the setup source.',
  project_default_agent_scope: 'Or choose project-owned setup as the setup source.',
};

/** The web app's next step for an error code, if it has one. */
export function remediation(code: unknown): string | null {
  return typeof code === 'string' && Object.hasOwn(projectSteps, code) ? projectSteps[code] ?? null : null;
}

/** `message`, followed by the web app's next step for `code` when there is one. */
export function withRemediation(message: string, code: unknown): string {
  const step = remediation(code);
  return step ? `${message.replace(/\.$/, '')}. ${step}` : message;
}
