import { describe, expect, it } from 'vitest';
import {
  accountAccess,
  accountStatus,
  chatAccountsChoice,
  googleRule,
  googleSummary,
  canChangeAny,
  signInBlocked,
  startingUse,
  usedBy,
  usesAnyService,
  type GoogleAccount,
} from './google';
import type { AccessLevel } from './types';

const account = (over: Partial<GoogleAccount> = {}): GoogleAccount => ({
  id: 'a1',
  name: 'Me',
  email: 'me@example.com',
  services: [
    { id: 'gmail', can_read: true, can_write: false },
    { id: 'contacts', can_read: true, can_write: false },
  ],
  can_write: false,
  all_files: false,
  needs_sign_in: false,
  ...over,
});

describe('accountStatus', () => {
  it('names a service left unticked at Google', () => {
    expect(accountStatus(account())).toBe('Connected');
    const services = [
      { id: 'gmail', can_read: true, can_write: false },
      { id: 'contacts', can_read: false, can_write: false },
    ];
    expect(accountStatus(account({ services }))).toContain('Needs permission: Contacts');
    expect(accountStatus(account({ services, needs_sign_in: true }))).toContain('Sign in again');
  });
});

describe('an account with writing', () => {
  const services = [
    { id: 'gmail', can_read: true, can_write: true },
    { id: 'drive', can_read: true, can_write: false },
    { id: 'contacts', can_read: true, can_write: false },
  ];
  it('says what Kitty may do', () => {
    expect(accountAccess(account())).toBe('Read only');
    expect(accountAccess(account({ can_write: true, all_files: true }))).toBe('Read and write');
    const all = account({ can_write: true, all_files: true, services });
    expect(accountAccess(all)).toBe('Read and write, all Drive files');
  });
  it('names a service whose writing was left unticked, never Contacts', () => {
    const status = accountStatus(account({ can_write: true, services }));
    expect(status).toContain('Needs permission: Google Drive.');
  });
});

describe('the accounts of one chat', () => {
  const chat = (...on: boolean[]) =>
    on.map((v, i) => ({ id: `a${i}`, name: `N${i}`, email: '', on: v }));
  it('are its provider’s until something is switched off', () => {
    expect(chatAccountsChoice(chat(true, true))).toBeNull();
    expect(chatAccountsChoice(chat(true, false))).toEqual(['a0']);
    expect(chatAccountsChoice(chat(false))).toEqual([]);
    expect(googleSummary(chat(true, true))).toBe('all accounts');
    expect(googleSummary(chat(true))).toBe('on');
    expect(googleSummary(chat(false, true))).toBe('N1');
    expect(googleSummary(chat(false, false))).toBe('off');
  });
});

describe('startingUse', () => {
  it('suggests the trusted for a new account and keeps what an old one has', () => {
    const providers = [
      { id: 'a', trusted: true, level: null },
      { id: 'b', trusted: false, level: 'on' as const },
    ];
    expect(startingUse(providers, true)).toEqual({ a: 'on', b: 'off' });
    expect(startingUse(providers, false)).toEqual({ a: 'off', b: 'on' });
  });
});

describe('googleRule', () => {
  it('puts a remembered answer in words', () => {
    expect(googleRule('google:a1:gmail_read', { a1: 'Me' })).toEqual({
      title: 'Google: Gmail',
      scope: 'reading Gmail in Me',
    });
    expect(googleRule('google:a1:gmail_write', { a1: 'Me' })?.scope).toBe(
      'private changes to Gmail in Me'
    );
    expect(googleRule('google:gone:drive_read', {})?.scope).toContain('disconnected');
    // Not known yet is not the same as gone.
    expect(googleRule('google:a1:drive_read', null)).toEqual({
      title: 'Google Drive',
      scope: 'reading Google Drive in one of your accounts',
    });
    expect(googleRule('google_search', {})).toBeNull();
    expect(googleRule('lean_file_read', {})).toBeNull();
  });
});

describe('signing in', () => {
  const form = { name: 'Me', services: ['gmail'], needsFile: false };
  it('says what is missing', () => {
    expect(signInBlocked(form)).toBeNull();
    expect(signInBlocked({ ...form, needsFile: true })).toContain('file');
    expect(signInBlocked({ ...form, name: ' ' })).toContain('name');
    expect(signInBlocked({ ...form, services: [] })).toContain('service');
  });
  it('offers changes only where something can be changed', () => {
    expect(canChangeAny(['contacts'])).toBe(false);
    expect(canChangeAny(['contacts', 'tasks'])).toBe(true);
  });
});

describe('who uses an account', () => {
  const access = (levels: Record<string, 'on' | 'ask' | 'off'>) => ({ levels, servers: {} });
  it('names the providers it is on for', () => {
    const providers = [
      { name: 'A', access: access({ 'google_account:a1': 'on' }) },
      { name: 'B', access: access({ 'google_account:a1': 'off' }) },
      { name: 'C', access: null },
    ];
    expect(usedBy('a1', providers)).toEqual(['A']);
  });
  it('knows when a provider may use none of an account’s services', () => {
    const uses = (levels: Record<string, AccessLevel>, over: Partial<GoogleAccount> = {}) =>
      usesAnyService(access(levels), account(over));
    expect(uses({ google_gmail_read: 'ask' })).toBe(true);
    expect(uses({ google_gmail_read: 'off', 'google_account:a1': 'on' })).toBe(false);
    // Not one this account has.
    expect(uses({ google_drive_read: 'on' })).toBe(false);
    // Writing counts only where the account can.
    expect(uses({ google_gmail_write: 'ask' })).toBe(false);
    expect(uses({ google_gmail_write: 'ask' }, { can_write: true })).toBe(true);
    expect(usesAnyService(null, account())).toBe(false);
  });
});
