import { describe, expect, it } from 'vitest';
import { isEngineFrame } from '@/lib/client/validate';
import type { EngineFrame } from '@/lib/client/types';
import { fixture } from './helpers';

describe('optional launch metadata', () => {
  it('accepts new and older slots, including omitted legacy sandboxed fields', () => {
    const frame = fixture<EngineFrame[]>('engine-frames.json').find(f => f.type === 'snapshot');
    expect(frame?.type).toBe('snapshot');
    if (frame?.type !== 'snapshot') throw new Error('snapshot fixture missing');
    const slot = frame.tabs.flatMap(t => t.slots)[0]!;
    expect(isEngineFrame({ ...frame })).toBe(true);
    slot.launch = { launch_id: slot.slot_id, subject: { kind: 'agent', name: 'custom-reviewer' }, runtime: 'builtin' };
    delete slot.sandboxed;
    expect(isEngineFrame({ ...frame })).toBe(true);
    slot.launch.runtime = 'future-backend';
    expect(isEngineFrame({ ...frame })).toBe(true);
  });
});
