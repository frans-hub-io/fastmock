import type { JournalEntry } from '../api/types';

export type InjectedFault = NonNullable<JournalEntry['fault']>;

const NAMES: Record<InjectedFault['kind'], string> = {
  delay: 'delay',
  dribble: 'slow body',
  error_status: 'error status',
  connection_reset: 'connection reset',
  empty_response: 'empty response',
  malformed_json: 'malformed JSON',
  random_data_then_close: 'random data, then close',
  malformed_response_chunk: 'malformed chunk',
};

/** A short label for the badge: `delay 1500 ms`, `error status 502`, `connection reset`. */
export function faultLabel(f: InjectedFault): string {
  const name = NAMES[f.kind];
  if (f.kind === 'error_status' && f.status != null) return `${name} ${String(f.status)}`;
  if ((f.kind === 'delay' || f.kind === 'dribble') && f.ms != null) return `${name} ${String(f.ms)} ms`;
  return name;
}

/** The sentence for the tooltip and the detail view: what was injected and by what. */
export function faultDetail(f: InjectedFault): string {
  const by = f.origin === 'chaos' ? `chaos rule ${f.rule ?? ''}`.trim() : 'the stub or global settings';
  const parts = [`${faultLabel(f)}, injected by ${by}`];
  if (f.kind === 'dribble' && f.chunks != null) parts.push(`${String(f.chunks)} chunks`);
  if (f.kind !== 'delay' && f.kind !== 'dribble' && f.ms != null) parts.push(`after a ${String(f.ms)} ms delay`);
  return parts.join(', ');
}
