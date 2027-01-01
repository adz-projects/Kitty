import { describe, expect, it } from 'vitest';
import {
  accountAccess,
  accountStatus,
  chatAccountsChoice,
  googleRule,
  googleSummary,
  startingUse,
  type GoogleAccount,
} from './google';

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
    expect(googleRule('google:a1:gmail_read', { a1: 'Me' })).toBe('reading Gmail in Me');
    expect(googleRule('google:a1:gmail_write', { a1: 'Me' })).toBe(
      'private changes to Gmail in Me'
    );
    expect(googleRule('google:gone:drive_read', {})).toContain('disconnected');
    expect(googleRule('google_search', {})).toBeNull();
    expect(googleRule('lean_file_read', {})).toBeNull();
  });
});
