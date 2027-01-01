import { expect, it, vi } from 'vitest';
import type { GoogleChatAccount } from '@/lib/google';

vi.mock('@/lib/ipc', () => ({ ipc: { googleChatAccounts: vi.fn() } }));

const { ipc } = await import('@/lib/ipc');
const { useGoogleChatStore } = await import('./googleChatStore');

const account = (on: boolean): GoogleChatAccount[] => [{ id: 'a', name: 'Me', email: '', on }];

it('keeps what was asked for last, whichever answers last', async () => {
  const answers: ((a: GoogleChatAccount[]) => void)[] = [];
  vi.mocked(ipc.googleChatAccounts).mockImplementation(
    () => new Promise((resolve) => answers.push(resolve))
  );
  const { refresh } = useGoogleChatStore.getState();
  const both = [refresh('s'), refresh('s')];
  answers[1](account(false));
  answers[0](account(true));
  await Promise.all(both);
  expect(useGoogleChatStore.getState().bySession.s).toEqual(account(false));

  // Not being able to ask again changes nothing.
  vi.mocked(ipc.googleChatAccounts).mockRejectedValue(new Error('down'));
  await refresh('s');
  expect(useGoogleChatStore.getState().bySession.s).toEqual(account(false));
});
