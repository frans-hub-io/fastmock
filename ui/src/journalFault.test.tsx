import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { AppRoutes } from './App';
import { tokenStore } from './api/http';
import { INFO, mockFetch, renderApp } from './test/render';

const TRACE = '4bf92f3577b34da6a3ce929d0e0e4736';

function entry(id: number, fault?: object) {
  return {
    id,
    at: new Date(Date.now() - id * 60_000).toISOString(),
    source: 'stubs',
    method: 'GET',
    path: `/orders/${String(id)}`,
    query: '',
    headers: {},
    body: '',
    status: 200,
    responseBody: '',
    matched: true,
    durationMs: 10,
    traceId: TRACE,
    ...(fault ? { fault } : {}),
  };
}

function api() {
  const seen: URL[] = [];
  const rows = [entry(1, { kind: 'delay', origin: 'config', ms: 1500 }), entry(2), entry(3, { kind: 'error_status', origin: 'chaos', rule: 'boom', status: 502 })];
  mockFetch((url) => {
    if (url.pathname === '/openapi.json') return { body: { paths: {}, components: { schemas: {} } } };
    if (url.pathname === '/__admin/info') return { body: INFO('viewer') };
    if (url.pathname === '/__admin/requests') {
      seen.push(url);
      return { body: { requests: rows, total: rows.length, offset: 0, limit: 200 } };
    }
    return undefined;
  });
  return seen;
}

beforeEach(() => {
  tokenStore.set('good');
  window.sessionStorage.clear();
  window.localStorage.clear();
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('journal injected faults and trace filter', () => {
  it('shows a badge for entries with an injected fault and none for the others', async () => {
    api();
    renderApp(<AppRoutes />, '/requests');
    const rows = await screen.findAllByTestId('journal-row');
    expect(rows).toHaveLength(3);
    const [first, second, third] = rows as [HTMLElement, HTMLElement, HTMLElement];
    expect(within(first).getByTestId('fault-badge')).toHaveTextContent('delay 1500 ms');
    expect(within(second).queryByTestId('fault-badge')).not.toBeInTheDocument();
    expect(within(third).getByTestId('fault-badge')).toHaveTextContent('error status 502');
  });

  it('explains the fault in the entry detail and links the trace id to the filter', async () => {
    api();
    renderApp(<AppRoutes />, '/requests?id=3');
    expect(await screen.findByTestId('fault-head')).toHaveTextContent('error status 502');
    expect(screen.getByTestId('fault-detail')).toHaveTextContent('injected by chaos rule boom');
    expect(screen.getByRole('link', { name: TRACE })).toHaveAttribute('href', `/requests?traceId=${TRACE}`);
  });

  it('sends the trace id filter from the address and from the input', async () => {
    const seen = api();
    renderApp(<AppRoutes />, `/requests?traceId=${TRACE}`);
    await screen.findAllByTestId('journal-row');
    expect(seen.at(-1)?.searchParams.get('traceId')).toBe(TRACE);
    expect(screen.getByLabelText('Trace id')).toHaveValue(TRACE);
    await userEvent.clear(screen.getByLabelText('Trace id'));
    await userEvent.type(screen.getByLabelText('Trace id'), '11111111111111111111111111111111');
    await waitFor(() => expect(seen.at(-1)?.searchParams.get('traceId')).toBe('11111111111111111111111111111111'));
  });
});
