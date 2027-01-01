import type { AccessLevel, AccessOptions, AccessPolicy } from './types';

/** Least to most. */
const ORDER: AccessLevel[] = ['off', 'ask', 'on'];

export const LEVEL_LABEL: Record<AccessLevel, string> = { off: 'Off', ask: 'Ask', on: 'On' };

/** A Google account's switch: the user's alone, suggested by nothing. */
const ACCOUNT = 'google_account:';

const EMPTY: AccessPolicy = { levels: {}, servers: {} };

/** The levels a provider starts with, by trust. */
export const suggestedFor = (options: AccessOptions, trusted: boolean): AccessPolicy =>
  trusted ? options.trusted : options.untrusted;

/** A capability's level, or a server's (`server:<id>`). `null`: not said. */
export function levelOf(policy: AccessPolicy | null | undefined, key: string): AccessLevel | null {
  if (!policy) return null;
  if (key.startsWith('server:')) {
    return policy.servers[key.slice('server:'.length)] ?? policy.servers_default ?? null;
  }
  return policy.levels[key] ?? null;
}

/** `policy` with one capability's or server's level set, or cleared. */
export function withLevel(
  policy: AccessPolicy | null | undefined,
  key: string,
  level: AccessLevel | null
): AccessPolicy {
  const base = policy ?? EMPTY;
  const server = key.startsWith('server:');
  const id = server ? key.slice('server:'.length) : key;
  const map = { ...(server ? base.servers : base.levels) };
  if (level === null) delete map[id];
  else map[id] = level;
  return server ? { ...base, servers: map } : { ...base, levels: map };
}

/** The stricter of two levels, where an absent one says nothing. */
export function stricter(a: AccessLevel | null, b: AccessLevel | null): AccessLevel | null {
  if (a === null || b === null) return a ?? b;
  return ORDER.indexOf(a) < ORDER.indexOf(b) ? a : b;
}

/** The levels a row offers. A setup may only be stricter than its provider,
    so those above `limit` are not among them. */
export function choices(canAsk: boolean, limit: AccessLevel | null = null): AccessLevel[] {
  const all = canAsk ? ORDER : ORDER.filter((l) => l !== 'ask');
  return limit === null ? all : all.filter((l) => ORDER.indexOf(l) <= ORDER.indexOf(limit));
}

/** What a row shows when nothing is said of it: nothing, or off for Google,
    which the engine keeps off until it is switched on. */
export const unsaid = (key: string): AccessLevel | null =>
  key.startsWith('google_') ? 'off' : null;

/** The level a row shows: its own, or for a setup the stricter of its own and
    its provider's (`limit`). */
export function shownLevel(
  value: AccessPolicy,
  limit: AccessPolicy | null | undefined,
  key: string
): AccessLevel | null {
  const own = levelOf(value, key);
  return limit ? stricter(own, levelOf(limit, key) ?? unsaid(key)) : (own ?? unsaid(key));
}

/** Whether every connected Google account is off here, so that what its
    services are set to means nothing. Not when the accounts are unknown. */
export function googleAccountsOff(
  options: AccessOptions,
  value: AccessPolicy,
  limit?: AccessPolicy | null
): boolean {
  const accounts = options.google_accounts ?? [];
  return (
    !options.google_unknown &&
    accounts.length > 0 &&
    accounts.every((a) => shownLevel(value, limit, ACCOUNT + a.id) === 'off')
  );
}

/** Whether the user cannot see a level: this device has no such thing, or
    Google is switched off. */
const isHidden = (key: string, options: AccessOptions): boolean =>
  !key.startsWith('server:') &&
  !options.capabilities.some(
    (c) => c.id === key && options.groups.some((group) => group.id === c.group)
  );

/** Whether two policies grant the same where the user can see it: a server
    named at the level it would have anyway makes no difference. Google
    accounts are left out: no level is suggested for one. */
export function sameAccess(a: AccessPolicy, b: AccessPolicy, options: AccessOptions): boolean {
  const keys = new Set([
    ...Object.keys(a.levels),
    ...Object.keys(b.levels),
    ...[...Object.keys(a.servers), ...Object.keys(b.servers)].map((id) => `server:${id}`),
    'server:',
  ]);
  return [...keys]
    .filter((k) => !isHidden(k, options))
    .every((k) => levelOf(a, k) === levelOf(b, k));
}

/** The suggested levels, for what the user can see: nothing else changes
    behind their back, and a Google account stays as they set it. */
export const withSuggested = (
  policy: AccessPolicy | null | undefined,
  suggested: AccessPolicy,
  options: AccessOptions
): AccessPolicy => ({
  ...suggested,
  levels: {
    ...suggested.levels,
    ...Object.fromEntries(
      Object.entries(policy?.levels ?? {}).filter(([id]) => isHidden(id, options))
    ),
  },
});

/** A provider's levels after its trust changed. Gained: each one still where
    Kitty put it follows, and those the user chose stay. Lost: none stays above
    what an untrusted provider starts with. */
export function afterTrustChange(
  policy: AccessPolicy | null | undefined,
  options: AccessOptions,
  trusted: boolean
): AccessPolicy | null | undefined {
  if (!policy) return policy;
  const from = suggestedFor(options, !trusted);
  const to = suggestedFor(options, trusted);
  const next = (level: AccessLevel, key: string): AccessLevel => {
    // No account is suggested to anyone, so losing trust takes each away.
    const suggested = levelOf(to, key) ?? (key.startsWith(ACCOUNT) ? 'off' : null);
    if (!trusted) return stricter(level, suggested) ?? level;
    return level === levelOf(from, key) ? (suggested ?? level) : level;
  };
  return {
    ...policy,
    levels: Object.fromEntries(
      Object.entries(policy.levels).map(([id, level]) => [id, next(level, id)])
    ),
    servers: Object.fromEntries(
      Object.entries(policy.servers).map(([id, level]) => [id, next(level, `server:${id}`)])
    ),
    servers_default: policy.servers_default && next(policy.servers_default, 'server:'),
  };
}

/** The levels the user last chose, and the trust they were chosen under. */
export interface ChosenAccess {
  policy: AccessPolicy | null | undefined;
  trusted: boolean;
}

/** What a form shows for `chosen` at the trust it has now. Worked out from
    the choice each time, so an address half typed, or trust ticked and
    unticked, gives the choice back. */
export const accessAt = (
  chosen: ChosenAccess,
  options: AccessOptions,
  trusted: boolean
): AccessPolicy | null | undefined =>
  trusted === chosen.trusted ? chosen.policy : afterTrustChange(chosen.policy, options, trusted);

/** How many rows a setup is stricter on. */
export const strictCount = (policy: AccessPolicy | null | undefined): number =>
  policy ? Object.keys(policy.levels).length + Object.keys(policy.servers).length : 0;
