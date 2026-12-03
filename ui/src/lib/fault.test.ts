import { describe, expect, it } from 'vitest';
import { faultDetail, faultLabel, type InjectedFault } from './fault';

describe('injected fault labels', () => {
  it('names delays, statuses and plain faults', () => {
    expect(faultLabel({ kind: 'delay', origin: 'config', ms: 1500 })).toBe('delay 1500 ms');
    expect(faultLabel({ kind: 'error_status', origin: 'chaos', status: 502, rule: 'boom' })).toBe('error status 502');
    expect(faultLabel({ kind: 'connection_reset', origin: 'config' })).toBe('connection reset');
    expect(faultLabel({ kind: 'dribble', origin: 'config', ms: 900, chunks: 4 })).toBe('slow body 900 ms');
  });

  it('says who injected it and what came before', () => {
    const chaos: InjectedFault = { kind: 'connection_reset', origin: 'chaos', rule: 'cut', ms: 30 };
    expect(faultDetail(chaos)).toBe('connection reset, injected by chaos rule cut, after a 30 ms delay');
    expect(faultDetail({ kind: 'delay', origin: 'config', ms: 70 })).toBe('delay 70 ms, injected by the stub or global settings');
    expect(faultDetail({ kind: 'dribble', origin: 'config', ms: 100, chunks: 5 })).toContain('5 chunks');
  });
});
