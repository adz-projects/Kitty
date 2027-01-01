import { describe, expect, it } from 'vitest';
import {
  accessAt,
  afterTrustChange,
  choices,
  googleAccountsOff,
  levelOf,
  sameAccess,
  strictCount,
  stricter,
  withLevel,
  withSuggested,
} from './access';
import type { AccessOptions, AccessPolicy } from './types';

const trusted: AccessPolicy = {
  levels: { read_files: 'ask', memory: 'on' },
  servers: {},
  servers_default: 'on',
};
const untrusted: AccessPolicy = {
  levels: { read_files: 'ask', memory: 'off' },
  servers: {},
  servers_default: 'off',
};
const row = (id: string, group: string) => ({ id, group, label: id, help: '', can_ask: true });
const options: AccessOptions = {
  groups: [{ id: 'files', title: 'Files', help: '' }],
  capabilities: [
    row('read_files', 'files'),
    row('memory', 'files'),
    row('google_gmail_read', 'google'),
  ],
  trusted,
  untrusted,
  servers: [],
  google_accounts: null,
  google_unknown: false,
  engine_outdated: false,
};

describe('googleAccountsOff', () => {
  const account = (id: string) => ({ id, name: id, email: '' });
  const two = { ...options, google_accounts: [account('a'), account('b')] };
  const on = (...ids: string[]): AccessPolicy => ({
    levels: Object.fromEntries(ids.map((id) => [`google_account:${id}`, 'on' as const])),
    servers: {},
  });

  it('is so once no account is on', () => {
    expect(googleAccountsOff(two, on())).toBe(true);
    expect(googleAccountsOff(two, on('b'))).toBe(false);
  });

  it('follows the provider for a setup that says nothing, or is stricter', () => {
    expect(googleAccountsOff(two, on(), on('a'))).toBe(false);
    expect(googleAccountsOff(two, on(), on())).toBe(true);
    const off: AccessPolicy = { levels: { 'google_account:a': 'off' }, servers: {} };
    expect(googleAccountsOff(two, off, on('a'))).toBe(true);
  });

  it('is not claimed without accounts, or when they are unknown', () => {
    expect(googleAccountsOff(options, on())).toBe(false);
    expect(googleAccountsOff({ ...two, google_unknown: true }, on())).toBe(false);
  });
});

describe('levels', () => {
  it('reads a capability, a named server, and any other server', () => {
    const p = { ...trusted, servers: { a: 'ask' as const } };
    expect(levelOf(p, 'read_files')).toBe('ask');
    expect(levelOf(p, 'server:a')).toBe('ask');
    expect(levelOf(p, 'server:b')).toBe('on');
    expect(levelOf(p, 'something_new')).toBeNull();
    expect(levelOf(null, 'read_files')).toBeNull();
  });

  it('sets and clears a level without touching the original', () => {
    const p = withLevel(trusted, 'server:a', 'off');
    expect(p.servers).toEqual({ a: 'off' });
    expect(trusted.servers).toEqual({});
    expect(withLevel(p, 'server:a', null).servers).toEqual({});
    expect(withLevel(null, 'memory', 'off').levels).toEqual({ memory: 'off' });
  });

  it('offers a setup only what its provider allows', () => {
    expect(choices(true)).toEqual(['off', 'ask', 'on']);
    expect(choices(false)).toEqual(['off', 'on']);
    expect(choices(true, 'ask')).toEqual(['off', 'ask']);
    expect(choices(false, 'off')).toEqual(['off']);
    expect(stricter('ask', 'on')).toBe('ask');
    expect(stricter(null, 'on')).toBe('on');
  });
});

describe('trust', () => {
  it('moves untouched levels and keeps chosen ones', () => {
    expect(afterTrustChange(untrusted, options, true)).toEqual(trusted);
    const chosen = withLevel(withLevel(trusted, 'read_files', 'off'), 'server:a', 'ask');
    expect(afterTrustChange(chosen, options, false)).toEqual({
      levels: { read_files: 'off', memory: 'off' },
      servers: { a: 'off' },
      servers_default: 'off',
    });
    // Trust gained loosens only what was left as suggested.
    const strict = withLevel(untrusted, 'server:a', 'ask');
    expect(afterTrustChange(strict, options, true)?.servers).toEqual({ a: 'ask' });
    // A new provider has none yet: it is saved with the suggested ones.
    expect(afterTrustChange(undefined, options, true)).toBeUndefined();
  });

  it('gives the choice back when trust does', () => {
    const chosen = { policy: withLevel(trusted, 'server:a', 'on'), trusted: true };
    expect(accessAt(chosen, options, false)?.servers).toEqual({ a: 'off' });
    expect(accessAt(chosen, options, true)).toBe(chosen.policy);
  });

  it('ignores a server named at the level it has anyway', () => {
    expect(sameAccess(withLevel(trusted, 'server:a', 'on'), trusted, options)).toBe(true);
    expect(sameAccess(withLevel(trusted, 'server:a', 'ask'), trusted, options)).toBe(false);
    expect(sameAccess(trusted, untrusted, options)).toBe(false);
  });
});

it('counts where a setup is stricter', () => {
  expect(strictCount(null)).toBe(0);
  expect(strictCount({ levels: { memory: 'off' }, servers: { a: 'off' } })).toBe(2);
});

describe('google accounts', () => {
  const mine: AccessPolicy = {
    ...trusted,
    levels: { ...trusted.levels, 'google_account:a1': 'on' },
  };

  it('are the user’s own choice, never a suggested one', () => {
    expect(sameAccess(mine, trusted, options)).toBe(true);
    expect(withSuggested(mine, trusted, options)).toEqual(mine);
  });

  it('and what has no row changes nothing behind the user’s back', () => {
    const reads = withLevel(trusted, 'google_gmail_read', 'off');
    const other = withLevel(trusted, 'google_gmail_read', 'on');
    // Google is off, so its rows are not shown.
    expect(sameAccess(reads, other, options)).toBe(true);
    expect(withSuggested(other, reads, options)).toEqual(other);
    const groups = [...options.groups, { id: 'google', title: 'Google', help: '' }];
    const shown = { ...options, groups };
    expect(sameAccess(reads, other, shown)).toBe(false);
    expect(withSuggested(other, reads, shown)).toEqual(reads);
    // Nor has a phone one for what only a computer can do.
    const phone = withLevel(trusted, 'specialists', 'off');
    expect(sameAccess(phone, trusted, options)).toBe(true);
  });

  it('are taken from a provider that is no longer trusted', () => {
    expect(afterTrustChange(mine, options, false)?.levels['google_account:a1']).toBe('off');
    expect(afterTrustChange(mine, options, true)?.levels['google_account:a1']).toBe('on');
  });
});
