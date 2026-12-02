/** An owner-issued view. Receiving it never sends input or requests refresh. */
export const RECOVERY_STATES = ['checking', 'credential_delivered', 'continuation_delivered', 'awaiting_user_auth', 'automatic_exhausted', 'unsupported', 'resumed', 'failed', 'cancelled'] as const;
export const RECOVERY_ACTIONS = ['wait', 'authenticate_on_owner_host', 'authenticate_in_agent', 'update_caller_credential', 'check_configuration', 'continue_manually', 'retry_owner_locally', 'none'] as const;
export const RECOVERY_REASONS = ['login_needed', 'offline', 'rate_limited', 'lock_contended', 'configuration', 'unsupported', 'method_unqualified', 'host_check_unavailable', 'source_unreadable', 'credential_unchanged', 'refresh_disabled', 'program_status_disabled', 'frozen_environment', 'provider_owned', 'caller_owned', 'no_status_signal', 'no_admission_boundary', 'input_unavailable', 'input_control_held', 'manual_input_since_block', 'prompt_not_ready', 'delivery_failed', 'uncertain_delivery', 'attempt_budget_exhausted', 'binding_invalidated', 'stream_ended', 'execution_exited', 'user_cancelled', 'run_deadline', 'lease_expired'] as const;
export interface AuthRecoverySnapshot {
  episode: { episode_id: string; execution_id: string; stream_generation: number; authority_id: string; workflow_step?: { step_index: number; step_attempt: number } };
  revision: number;
  attempt_budget: number;
  state: typeof RECOVERY_STATES[number];
  attempt_count: number;
  reason?: typeof RECOVERY_REASONS[number];
  next_action: typeof RECOVERY_ACTIONS[number];
  outcome?: 'resumed_automatically' | 'manual_auth_required' | 'resumed_after_user_auth';
}
function record(value: unknown): value is Record<string, unknown> { return typeof value === 'object' && value !== null && !Array.isArray(value); }
const counter = (value: unknown, minimum: number) => typeof value === 'number' && Number.isSafeInteger(value) && value >= minimum;
const uuid = (value: unknown) => typeof value === 'string' && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value);
export function validateAuthRecovery(value: unknown): asserts value is AuthRecoverySnapshot {
  if (!record(value) || !record(value.episode) || !uuid(value.episode.episode_id) || !uuid(value.episode.authority_id)
    || typeof value.episode.execution_id !== 'string' || !/^exe_[0-9a-f]{32}$/i.test(value.episode.execution_id)
    || !counter(value.episode.stream_generation, 1) || !counter(value.revision, 1) || !counter(value.attempt_budget, 1)
    || !counter(value.attempt_count, 0) || (value.attempt_count as number) > (value.attempt_budget as number)
    || !(RECOVERY_STATES as readonly unknown[]).includes(value.state) || !(RECOVERY_ACTIONS as readonly unknown[]).includes(value.next_action)
    || (value.reason !== undefined && !(RECOVERY_REASONS as readonly unknown[]).includes(value.reason))
    || (value.outcome !== undefined && !['resumed_automatically', 'manual_auth_required', 'resumed_after_user_auth'].includes(value.outcome as string))) throw new Error('Invalid auth recovery state');
  if (['unsupported', 'failed', 'cancelled', 'automatic_exhausted', 'awaiting_user_auth'].includes(value.state as string) && value.reason === undefined) throw new Error('Missing recovery reason');
}
export function authRecoveryText(snapshot: AuthRecoverySnapshot): string {
  const states: Record<AuthRecoverySnapshot['state'], string> = {
    checking: 'Checking credentials', credential_delivered: 'Credential delivered; waiting for the agent',
    continuation_delivered: 'Continuation delivered; waiting for the agent', awaiting_user_auth: 'Waiting for login',
    automatic_exhausted: 'Automatic attempts exhausted', unsupported: 'Recovery unsupported', resumed: 'Resumed', failed: 'Recovery failed', cancelled: 'Recovery ended',
  };
  const actions: Record<AuthRecoverySnapshot['next_action'], string> = {
    wait: '', none: '', authenticate_on_owner_host: 'Log in on the execution owner’s host.',
    authenticate_in_agent: 'Log in through the live agent.', update_caller_credential: 'Update the caller credential.',
    check_configuration: 'Check configuration.', continue_manually: 'Continue manually when ready.', retry_owner_locally: 'Retry locally at the execution owner.',
  };
  return `${states[snapshot.state]} (${snapshot.attempt_count}/${snapshot.attempt_budget}). ${actions[snapshot.next_action]}`.trim();
}
