import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { SessionAccess } from '@/lib/types';

const ipc = vi.hoisted(() => ({ getSessionAccess: vi.fn(), setSessionFullAccess: vi.fn() }));
vi.mock('@/lib/ipc', () => ({ ipc }));

import { mayUseFolders, useAccessStore } from './accessStore';

const limited: SessionAccess = { full: false, working_folder: false, limited: true };
const full: SessionAccess = { full: true, working_folder: true, limited: true };

beforeEach(() => {
  vi.resetAllMocks();
  useAccessStore.setState({ bySession: {} });
});

describe('accessStore', () => {
  it('shows what the engine holds after a change', async () => {
    ipc.getSessionAccess.mockResolvedValue(full);
    await useAccessStore.getState().setFull('s1', true);
    expect(ipc.setSessionFullAccess).toHaveBeenCalledWith('s1', true);
    expect(useAccessStore.getState().bySession.s1).toEqual(full);
  });

  it('does not claim full access the engine refused', async () => {
    ipc.setSessionFullAccess.mockRejectedValue('engine is restarting');
    ipc.getSessionAccess.mockResolvedValue(limited);
    await expect(useAccessStore.getState().setFull('s1', true)).rejects.toBe(
      'engine is restarting'
    );
    expect(useAccessStore.getState().bySession.s1).toEqual(limited);
  });

  it('keeps what it knew when it cannot ask', async () => {
    useAccessStore.setState({ bySession: { s1: full } });
    ipc.getSessionAccess.mockRejectedValue('down');
    await useAccessStore.getState().refresh('s1');
    expect(useAccessStore.getState().bySession.s1).toEqual(full);
  });
});

it('offers folders until it knows better', () => {
  const state = { bySession: { s1: limited, s2: full } };
  expect(mayUseFolders(state, 'unknown')).toBe(true);
  expect(mayUseFolders(state, 's1')).toBe(false);
  expect(mayUseFolders(state, 's2')).toBe(true);
});

it('knows what will limit a chat not started yet', async () => {
  ipc.getSessionAccess.mockResolvedValue(limited);
  await useAccessStore.getState().refresh(null);
  expect(mayUseFolders(useAccessStore.getState(), null)).toBe(false);
  expect(mayUseFolders(useAccessStore.getState(), 's1')).toBe(true);
});
