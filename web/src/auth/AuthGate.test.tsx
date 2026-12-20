import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { PasswordSettings } from './AccessSettings';
import { AuthGate } from './AuthGate';
import { announcePasswordChange, useAuthStore } from './store';
import { authenticatedFetch, setCsrfToken } from './transport';

const testCsrf = crypto.randomUUID();

beforeEach(() => { useAuthStore.setState({ session: null, error: null }); setCsrfToken(null); });
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

it('does not mount business UI before checking authentication and supports login', async () => {
  const fetcher = vi.fn().mockResolvedValueOnce(Response.json({ password_enabled: true, authenticated: false }))
    .mockResolvedValueOnce(Response.json({ password_enabled: true, authenticated: true, csrf_token: testCsrf }));
  vi.stubGlobal('fetch', fetcher);
  render(<AuthGate><div>Protected editor</div></AuthGate>);
  expect(screen.queryByText('Protected editor')).not.toBeInTheDocument();
  const input = await screen.findByLabelText('Password');
  fireEvent.change(input, { target: { value: 'test-only-password' } });
  fireEvent.click(screen.getByRole('button', { name: 'Sign in' }));
  expect(await screen.findByText('Protected editor')).toBeInTheDocument();
  expect(localStorage.getItem('password')).toBeNull();
  act(() => window.dispatchEvent(new Event('videnoa-auth-expired')));
  expect(screen.queryByText('Protected editor')).not.toBeInTheDocument();
  expect(screen.getByLabelText('Password')).toHaveValue('');
});

it('opens without a password and fails closed if the status endpoint fails', async () => {
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(Response.json({ password_enabled: false, authenticated: false })));
  const view = render(<AuthGate><div>Open editor</div></AuthGate>);
  expect(await screen.findByText('Open editor')).toBeInTheDocument();
  view.unmount();
  useAuthStore.setState({ session: null, error: null });
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response('', { status: 503 })));
  render(<AuthGate><div>Protected editor</div></AuthGate>);
  expect(await screen.findByRole('button', { name: 'Retry' })).toBeInTheDocument();
  expect(screen.queryByText('Protected editor')).not.toBeInTheDocument();
});

it('adds CSRF to writes and routes business 401 responses to the login boundary', async () => {
  const fetcher = vi.fn().mockResolvedValue(new Response('', { status: 401 }));
  vi.stubGlobal('fetch', fetcher);
  const expired = vi.fn();
  window.addEventListener('videnoa-auth-expired', expired);
  setCsrfToken(testCsrf);
  await authenticatedFetch('/api/jobs/example', { method: 'DELETE' });
  const init = fetcher.mock.calls[0][1] as RequestInit;
  expect(new Headers(init.headers).get('x-csrf-token')).toBe(testCsrf);
  expect(expired).toHaveBeenCalledOnce();
  window.removeEventListener('videnoa-auth-expired', expired);
});

// A password change in another tab rotates the session, so this tab's CSRF
// token goes stale and its next write gets 403.
it('refetches the CSRF token once on a 403 write and retries it once', async () => {
  const fresh = crypto.randomUUID();
  const sessions: string[] = [];
  const fetcher = vi.fn(async (url: string, init?: RequestInit) => {
    if (url === '/api/auth/session') {
      sessions.push(url);
      return Response.json({ password_enabled: true, authenticated: true, csrf_token: fresh });
    }
    const token = new Headers(init?.headers).get('x-csrf-token');
    return new Response('', { status: token === fresh ? 200 : 403 });
  });
  vi.stubGlobal('fetch', fetcher);
  setCsrfToken(testCsrf);

  const [first, second] = await Promise.all([
    authenticatedFetch('/api/workflows', { method: 'POST', body: '{}' }),
    authenticatedFetch('/api/config', { method: 'PUT', body: '{}' }),
  ]);

  expect(first.status).toBe(200);
  expect(second.status).toBe(200);
  expect(sessions).toHaveLength(1);
  expect(fetcher).toHaveBeenCalledTimes(5);
});

it('does not retry reads, auth calls, writes without a token, or a second 403', async () => {
  const fetcher = vi.fn(async (url: string) => url === '/api/auth/session'
    ? Response.json({ password_enabled: true, authenticated: true, csrf_token: crypto.randomUUID() })
    : new Response('', { status: 403 }));
  vi.stubGlobal('fetch', fetcher);

  expect((await authenticatedFetch('/api/workflows', { method: 'POST' })).status).toBe(403);
  expect(fetcher).toHaveBeenCalledTimes(1);

  setCsrfToken(testCsrf);
  fetcher.mockClear();
  expect((await authenticatedFetch('/api/config')).status).toBe(403);
  expect((await authenticatedFetch('/api/auth/logout', { method: 'POST' })).status).toBe(403);
  expect(fetcher).toHaveBeenCalledTimes(2);

  fetcher.mockClear();
  expect((await authenticatedFetch('/api/workflows', { method: 'POST' })).status).toBe(403);
  expect(fetcher.mock.calls.map(([url]) => url)).toEqual(['/api/workflows', '/api/auth/session', '/api/workflows']);
});

it('tells other tabs about a password change so they refresh their session', async () => {
  // Stands in for another tab of the same browser.
  const otherTab = new BroadcastChannel('videnoa-auth');
  const received: unknown[] = [];
  otherTab.onmessage = (event: MessageEvent) => { received.push(event.data); };
  const fetcher = vi.fn().mockResolvedValue(Response.json({ password_enabled: true, authenticated: true, csrf_token: testCsrf }));
  vi.stubGlobal('fetch', fetcher);
  const changed = vi.fn();
  window.addEventListener('videnoa-password-changed', changed);
  render(<AuthGate><div>Protected editor</div></AuthGate>);
  expect(await screen.findByText('Protected editor')).toBeInTheDocument();
  fetcher.mockClear();

  otherTab.postMessage('password-changed');

  await vi.waitFor(() => expect(fetcher).toHaveBeenCalledWith('/api/auth/session', expect.anything()));
  expect(changed).toHaveBeenCalledOnce();
  window.removeEventListener('videnoa-password-changed', changed);

  announcePasswordChange();
  await vi.waitFor(() => expect(received).toEqual(['password-changed']));
  otherTab.close();
});

// A network failure rejects with e.g. "Failed to fetch", which used to be
// rendered as the raw i18n key "auth.Failed to fetch".
it('shows a generic message when sign-in fails unexpectedly', async () => {
  const fetcher = vi.fn().mockResolvedValueOnce(Response.json({ password_enabled: true, authenticated: false }))
    .mockRejectedValueOnce(new TypeError('Failed to fetch'));
  vi.stubGlobal('fetch', fetcher);
  render(<AuthGate><div>Protected editor</div></AuthGate>);
  fireEvent.change(await screen.findByLabelText('Password'), { target: { value: 'test-only-password' } });
  fireEvent.click(screen.getByRole('button', { name: 'Sign in' }));
  expect(await screen.findByRole('alert')).toHaveTextContent('Unable to complete the request. Please retry.');
});

it('keeps a fresh sign-in when an older session check resolves after it', async () => {
  let resolveCheck: (response: Response) => void = () => {};
  const fetcher = vi.fn()
    .mockReturnValueOnce(new Promise<Response>((resolve) => { resolveCheck = resolve; }))
    .mockResolvedValue(Response.json({}));
  vi.stubGlobal('fetch', fetcher);

  const check = useAuthStore.getState().refresh();
  useAuthStore.getState().accept({ password_enabled: true, authenticated: true, csrf_token: testCsrf });
  resolveCheck(Response.json({ password_enabled: true, authenticated: false }));
  await check;

  expect(useAuthStore.getState().session?.authenticated).toBe(true);
  await authenticatedFetch('/api/jobs/example', { method: 'DELETE' });
  const init = fetcher.mock.calls[1][1] as RequestInit;
  expect(new Headers(init.headers).get('x-csrf-token')).toBe(testCsrf);
});

it('shows a generic message when a password change fails unexpectedly', async () => {
  useAuthStore.setState({ session: { password_enabled: true, authenticated: true }, error: null });
  vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new TypeError('Failed to fetch')));
  render(<PasswordSettings />);
  fireEvent.change(screen.getByLabelText('New password'), { target: { value: 'test-only-password' } });
  fireEvent.change(screen.getByLabelText('Confirm password'), { target: { value: 'test-only-password' } });
  fireEvent.click(screen.getByRole('button', { name: 'Change password' }));
  expect(await screen.findByRole('alert')).toHaveTextContent('Unable to complete the request. Please retry.');
});

it('refuses a new password that starts or ends with whitespace before sending it', () => {
  useAuthStore.setState({ session: { password_enabled: true, authenticated: true }, error: null });
  const fetcher = vi.fn();
  vi.stubGlobal('fetch', fetcher);
  render(<PasswordSettings />);
  for (const value of [' secret', 'secret ', '\u3000secret']) {
    fireEvent.change(screen.getByLabelText('New password'), { target: { value } });
    fireEvent.change(screen.getByLabelText('Confirm password'), { target: { value } });
    fireEvent.click(screen.getByRole('button', { name: 'Change password' }));
    expect(screen.getByRole('alert')).toHaveTextContent('not start or end with whitespace');
  }
  expect(fetcher).not.toHaveBeenCalled();
});

it('stays on the login screen when an in-flight refresh resolves after videnoa-auth-expired', async () => {
  let resolveRefresh: (response: Response) => void = () => {};
  const fetcher = vi.fn()
    .mockResolvedValueOnce(Response.json({ password_enabled: true, authenticated: true, csrf_token: testCsrf }))
    .mockReturnValueOnce(new Promise<Response>((resolve) => { resolveRefresh = resolve; }));
  vi.stubGlobal('fetch', fetcher);

  render(<AuthGate><div>Protected editor</div></AuthGate>);
  expect(await screen.findByText('Protected editor')).toBeInTheDocument();

  const check = useAuthStore.getState().refresh();
  act(() => window.dispatchEvent(new Event('videnoa-auth-expired')));
  expect(screen.queryByText('Protected editor')).not.toBeInTheDocument();
  expect(screen.getByLabelText('Password')).toBeInTheDocument();

  await act(async () => {
    resolveRefresh(Response.json({ password_enabled: true, authenticated: true, csrf_token: testCsrf }));
    await check;
  });

  expect(useAuthStore.getState().session?.authenticated).toBe(false);
  expect(screen.queryByText('Protected editor')).not.toBeInTheDocument();
  expect(screen.getByLabelText('Password')).toBeInTheDocument();
});

function deferredResponse() {
  let resolve!: (response: Response) => void;
  const promise = new Promise<Response>((done) => { resolve = done; });
  return { promise, resolve };
}

// Two requests expire together; the user signs in again after the first.
it('does not sign out a new session for a 401 sent by the previous one', async () => {
  const late = deferredResponse();
  vi.stubGlobal('fetch', vi.fn().mockReturnValueOnce(late.promise));
  const expired = vi.fn();
  window.addEventListener('videnoa-auth-expired', expired);
  try {
    useAuthStore.getState().accept({ password_enabled: true, authenticated: true, csrf_token: testCsrf });
    const request = authenticatedFetch('/api/jobs');
    useAuthStore.getState().accept({ password_enabled: true, authenticated: false });
    useAuthStore.getState().accept({ password_enabled: true, authenticated: true, csrf_token: crypto.randomUUID() });

    late.resolve(new Response('', { status: 401 }));
    expect((await request).status).toBe(401);
    expect(expired).not.toHaveBeenCalled();
  } finally {
    window.removeEventListener('videnoa-auth-expired', expired);
  }
});

it('neither retries an old session write nor lets its token refresh replace the new token', async () => {
  const fresh = crypto.randomUUID();
  const staleSession = deferredResponse();
  const calls: Array<{ url: string; token: string | null }> = [];
  vi.stubGlobal('fetch', vi.fn((url: string, init?: RequestInit) => {
    calls.push({ url, token: new Headers(init?.headers).get('x-csrf-token') });
    if (url === '/api/auth/session') return staleSession.promise;
    return Promise.resolve(new Response('', { status: calls.length === 1 ? 403 : 200 }));
  }));
  useAuthStore.getState().accept({ password_enabled: true, authenticated: true, csrf_token: testCsrf });

  const oldWrite = authenticatedFetch('/api/workflows', { method: 'POST', body: '{}' });
  await vi.waitFor(() => expect(calls.map((call) => call.url)).toContain('/api/auth/session'));
  // The user signs out and in again while the old session's token is re-read.
  useAuthStore.getState().accept({ password_enabled: true, authenticated: false });
  useAuthStore.getState().accept({ password_enabled: true, authenticated: true, csrf_token: fresh });
  staleSession.resolve(Response.json({ password_enabled: true, authenticated: true, csrf_token: crypto.randomUUID() }));

  expect((await oldWrite).status).toBe(403);
  expect(calls.filter((call) => call.url === '/api/workflows')).toHaveLength(1);
  await authenticatedFetch('/api/config', { method: 'PUT', body: '{}' });
  expect(calls.at(-1)).toEqual({ url: '/api/config', token: fresh });
});

// Another tab changed the password: this tab re-reads its session and gets a
// rotated one, while a request sent before the rotation is still in flight.
it('does not sign out a session refreshed after rotation for a 401 sent before it', async () => {
  const late = deferredResponse();
  const rotated = crypto.randomUUID();
  vi.stubGlobal('fetch', vi.fn((url: string) => (url === '/api/auth/session'
    ? Promise.resolve(Response.json({ password_enabled: true, authenticated: true, csrf_token: rotated }))
    : late.promise)));
  const expired = vi.fn();
  window.addEventListener('videnoa-auth-expired', expired);
  try {
    useAuthStore.getState().accept({ password_enabled: true, authenticated: true, csrf_token: testCsrf });
    const request = authenticatedFetch('/api/jobs');
    await useAuthStore.getState().refresh();
    expect(useAuthStore.getState().session?.csrf_token).toBe(rotated);

    late.resolve(new Response('', { status: 401 }));
    expect((await request).status).toBe(401);
    expect(expired).not.toHaveBeenCalled();
  } finally {
    window.removeEventListener('videnoa-auth-expired', expired);
  }
});
