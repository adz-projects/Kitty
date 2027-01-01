import { describe, expect, it } from 'vitest';
import {
  accessAt,
  afterTrustChange,
  choices,
  levelOf,
  sameAccess,
  strictCount,
  stricter,
  withAccountsOf,
  withLevel,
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
const options: AccessOptions = {
  groups: [],
  capabilities: [],
  trusted,
  untrusted,
  servers: [],
  google_accounts: null,
  engine_outdated: false,
};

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
    expect(sameAccess(withLevel(trusted, 'server:a', 'on'), trusted)).toBe(true);
    expect(sameAccess(withLevel(trusted, 'server:a', 'ask'), trusted)).toBe(false);
    expect(sameAccess(trusted, untrusted)).toBe(false);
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
    expect(sameAccess(mine, trusted)).toBe(true);
    expect(withAccountsOf(trusted, mine)).toEqual(mine);
    // Nor any of Google while it is off.
    const reads = withLevel(trusted, 'google_gmail_read', 'off');
    const other = withLevel(trusted, 'google_gmail_read', 'on');
    expect(sameAccess(reads, other)).toBe(false);
    expect(sameAccess(reads, other, false)).toBe(true);
  });

  it('are taken from a provider that is no longer trusted', () => {
    expect(afterTrustChange(mine, options, false)?.levels['google_account:a1']).toBe('off');
    expect(afterTrustChange(mine, options, true)?.levels['google_account:a1']).toBe('on');
  });
});
