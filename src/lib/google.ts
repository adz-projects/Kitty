import type { AccessLevel, AccessPolicy } from './types';

/** One Google service on an account (`GET /api/google/accounts`). */
export interface GoogleService {
  id: string;
  /** Whether Google gave permission for it when the user signed in. */
  can_read: boolean;
  can_write: boolean;
}

export interface GoogleAccount {
  id: string;
  name: string;
  email: string;
  services: GoogleService[];
  can_write: boolean;
  all_files: boolean;
  /** The sign-in no longer works; the user has to do it again. */
  needs_sign_in: boolean;
}

/** Settings → Google. `error` says why there are no accounts to show. */
export interface GoogleOverview {
  enabled: boolean;
  accounts: GoogleAccount[];
  error: string | null;
}

/** A service that does not answer yet, and why. */
export interface GoogleProblem {
  service: string;
  message: string;
}

export interface GoogleSignIn {
  /** An account already there, or `null` for a new one. */
  account: string | null;
  name: string;
  services: string[];
  can_write: boolean;
  /** With `can_write`: also Drive files Kitty did not make. */
  all_files: boolean;
  /** Use the file picked last, rather than the client the account has. */
  use_client_file: boolean;
}

/** One account a chat's provider may use, and whether the chat does. */
export interface GoogleChatAccount {
  id: string;
  name: string;
  email: string;
  on: boolean;
}

/** A question about Google, as the engine words it. `title` follows "wants
    to". Kitty's own has `lines` (label and text); Google's has its `message`
    (Markdown), its question and the labels of its two answers. */
export interface GoogleCard {
  by: 'kitty' | 'google';
  title: string;
  place: string;
  model: string;
  lines?: [string, string][];
  message?: string;
  question?: string;
  allow?: string;
  deny?: string;
  /** It takes something away: say so in the button's colour. */
  danger?: boolean;
}

export const GOOGLE_SERVICES: { id: string; label: string }[] = [
  { id: 'gmail', label: 'Gmail' },
  { id: 'drive', label: 'Google Drive' },
  { id: 'calendar', label: 'Google Calendar' },
  { id: 'tasks', label: 'Google Tasks' },
  { id: 'contacts', label: 'Contacts' },
];

export const serviceLabel = (id: string): string =>
  GOOGLE_SERVICES.find((s) => s.id === id)?.label ?? id;

/** Google's own page that makes a project, switches the services on and makes
    the sign-in client, all at once. A phone needs the other kind of client:
    Google does not let a desktop one sign in there. Pure. */
export const googleSetupPage = (phone: boolean): string =>
  `https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&isAgent=true&clientType=${phone ? 'web' : 'desktop'}`;

/** Where Google sends the browser back to on a phone. The same as
    `kitty_google::oauth::WEB_REDIRECT`. */
export const GOOGLE_PHONE_REDIRECT = 'http://localhost:47813/google';

/** Where the user takes Kitty's access back by hand. */
export const GOOGLE_CONNECTIONS = 'https://myaccount.google.com/connections';

/** The permission key of an account's switch. */
export const accountKey = (id: string): string => `google_account:${id}`;

/** What Kitty may do in an account, for its line. Pure. */
export function accountAccess(account: GoogleAccount): string {
  if (!account.can_write) return 'Read only';
  return account.all_files && account.services.some((s) => s.id === 'drive')
    ? 'Read and write, all Drive files'
    : 'Read and write';
}

/** Why the sign-in cannot start yet, or `null` when it can. Pure. */
export function signInBlocked(form: {
  name: string;
  services: string[];
  needsFile: boolean;
}): string | null {
  if (form.needsFile) return 'Choose the file you downloaded from Google first.';
  if (form.name.trim() === '') return 'Give the account a name.';
  if (form.services.length === 0) return 'Choose at least one service.';
  return null;
}

/** Whether anything in `services` can be changed at all: contacts cannot.
    Pure. */
export const canChangeAny = (services: string[]): boolean => services.some((s) => s !== 'contacts');

/** The providers whose models may use an account, by name. Pure. */
export const usedBy = (
  accountId: string,
  providers: { name: string; access?: AccessPolicy | null }[]
): string[] =>
  providers.filter((p) => p.access?.levels[accountKey(accountId)] === 'on').map((p) => p.name);

/** Whether a provider's models may use any service of an account. Switching the
    account on for one where they may not does nothing. Pure. */
export const usesAnyService = (
  access: AccessPolicy | null | undefined,
  account: Pick<GoogleAccount, 'services' | 'can_write'>
): boolean =>
  account.services.some((s) =>
    (account.can_write ? ['read', 'write'] : ['read']).some(
      (what) => (access?.levels[`google_${s.id}_${what}`] ?? 'off') !== 'off'
    )
  );

/** What a chat may use, for its menu. Pure. */
export const googleSummary = (accounts: GoogleChatAccount[]): string => {
  const on = accounts.filter((a) => a.on);
  if (on.length === accounts.length) return accounts.length === 1 ? 'on' : 'all accounts';
  return on.length === 0 ? 'off' : on.map((a) => a.name).join(', ');
};

/** What to store for a chat: `null`, so that it follows its provider, unless
    something is switched off. Pure. */
export const chatAccountsChoice = (accounts: GoogleChatAccount[]): string[] | null =>
  accounts.every((a) => a.on) ? null : accounts.filter((a) => a.on).map((a) => a.id);

/** What an account's line says about its state. Pure. */
export function accountStatus(account: GoogleAccount): string {
  if (account.needs_sign_in) return 'Google no longer accepts this sign-in. Sign in again.';
  const missing = account.services
    .filter((s) => !s.can_read || (account.can_write && s.id !== 'contacts' && !s.can_write))
    .map((s) => serviceLabel(s.id));
  if (missing.length > 0)
    return `Needs permission: ${missing.join(', ')}. Sign in again to give it.`;
  return 'Connected';
}

/** Whose models may use an account when the user is first asked: a suggestion
    they see and can change before anything is saved. Pure. */
export const startingUse = (
  accounts: { id: string; trusted: boolean; level: AccessLevel | null }[],
  isNew: boolean
): Record<string, AccessLevel> =>
  Object.fromEntries(
    accounts.map((a) => [a.id, isNew ? (a.trusted ? 'on' : 'off') : (a.level ?? 'off')])
  );

/** A remembered answer for a Google service (`google:<account>:<service>_read`)
    in words, or `null` when the rule is not one. `accounts` is `null` while
    their names are not known. Pure. */
export function googleRule(
  toolName: string,
  accounts: Record<string, string> | null
): { title: string; scope: string } | null {
  const [kind, account, what] = toolName.split(':');
  if (kind !== 'google' || !account || !what) return null;
  const service = serviceLabel(what.replace(/_(read|write)$/, ''));
  const verb = what.endsWith('_write') ? 'private changes to' : 'reading';
  const where = accounts
    ? (accounts[account] ?? 'an account you disconnected')
    : 'one of your accounts';
  const title = service.startsWith('Google') ? service : `Google: ${service}`;
  return { title, scope: `${verb} ${service} in ${where}` };
}
