import { create } from 'zustand';
import { authenticatedFetch, setCsrfToken, startAuthGeneration } from './transport';

export interface Session {
  password_enabled: boolean;
  authenticated: boolean;
  csrf_token?: string | null;
  expires_at?: number | null;
  idle_expires_at?: number | null;
}
interface AuthState {
  session: Session | null;
  error: string | null;
  refresh: () => Promise<void>;
  accept: (session: Session) => void;
}
// Bumped by every accept and refresh, so a session check that resolves after a
// newer one (or after a sign-in) is ignored instead of overwriting it.
let authEpoch = 0;
export const useAuthStore = create<AuthState>((set, get) => ({
  session: null,
  error: null,
  // Every accepted session (sign-in, sign-out, expiry, password change) ends
  // the requests of the one before it.
  accept: (session) => { authEpoch += 1; startAuthGeneration(); setCsrfToken(session.csrf_token ?? null); set({ session, error: null }); },
  refresh: async () => {
    authEpoch += 1;
    const epoch = authEpoch;
    try {
      const session = await authRequest('/api/auth/session');
      if (epoch !== authEpoch) return;
      // A different session (another tab changed the password, or signed in
      // or out) ends the requests of the one before it, as accept does.
      const prev = get().session;
      if (
        prev !== null
        && (prev.authenticated !== session.authenticated
          || prev.password_enabled !== session.password_enabled
          || prev.csrf_token !== session.csrf_token)
      ) {
        startAuthGeneration();
      }
      setCsrfToken(session.csrf_token ?? null);
      set({ session, error: null });
    } catch (error) {
      if (epoch !== authEpoch) return;
      set({ session: null, error: error instanceof Error ? error.message : 'Unable to check access status' });
    }
  },
}));
/** Channel shared by this browser's tabs of this worker UI. */
const AUTH_CHANNEL = 'videnoa-auth';
const PASSWORD_CHANGED = 'password-changed';

// One channel per tab: a channel does not receive its own messages, so the tab
// that changed the password is not told about it again.
let authChannel: BroadcastChannel | null = null;
const passwordChangeListeners = new Set<() => void>();
function channel(): BroadcastChannel | null {
  if (typeof BroadcastChannel === 'undefined') return null;
  if (!authChannel) {
    authChannel = new BroadcastChannel(AUTH_CHANNEL);
    authChannel.onmessage = (event: MessageEvent) => {
      if (event.data === PASSWORD_CHANGED) passwordChangeListeners.forEach((listener) => { listener(); });
    };
  }
  return authChannel;
}

/** Tell this browser's other tabs that the password changed, so they refresh their session. */
export function announcePasswordChange(): void {
  channel()?.postMessage(PASSWORD_CHANGED);
}

/** Call `onChange` when another tab announces a password change; returns the unsubscribe. */
export function onPasswordChangeElsewhere(onChange: () => void): () => void {
  channel();
  passwordChangeListeners.add(onChange);
  return () => { passwordChangeListeners.delete(onChange); };
}

const AUTH_ERROR_KEYS = ['unauthorized', 'rateLimited', 'requestFailed', 'passwordInvalid'] as const;
export type AuthErrorKey = (typeof AUTH_ERROR_KEYS)[number];

/** The `auth.*` message key for a failed auth request; anything unexpected is `requestFailed`. */
export function authErrorKey(error: unknown): AuthErrorKey {
  const message = error instanceof Error ? error.message : '';
  return AUTH_ERROR_KEYS.find((key) => key === message) ?? 'requestFailed';
}

export async function authRequest(url: string, method = 'GET', body?: unknown): Promise<Session> {
  const response = await authenticatedFetch(url, {
    method,
    ...(body === undefined ? {} : { headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }),
  });
  if (!response.ok) {
    if (response.status === 401) throw new Error('unauthorized');
    if (response.status === 429) throw new Error('rateLimited');
    throw new Error('requestFailed');
  }
  const result: unknown = await response.json();
  if (url.endsWith('/logout')) return { password_enabled: true, authenticated: false };
  if (!result || typeof result !== 'object' || !('password_enabled' in result) || typeof result.password_enabled !== 'boolean' || !('authenticated' in result) || typeof result.authenticated !== 'boolean') throw new Error('requestFailed');
  return result as Session;
}
