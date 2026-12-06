import { describe, expect, it } from 'vitest';
import { remediation, withRemediation } from '@/lib/client/remediation';

describe('project error remediation', () => {
  it('adds the web step after a neutral message for a known code', () => {
    expect(withRemediation('project not found: web', 'project_not_found')).toBe('project not found: web. Reload the project list and choose an existing project.');
  });

  it('leaves other codes, prototype keys and missing codes unchanged', () => {
    expect(withRemediation('Setup is in use', 'project_in_use')).toBe('Setup is in use');
    expect(remediation('toString')).toBeNull();
    expect(remediation(undefined)).toBeNull();
  });
});
