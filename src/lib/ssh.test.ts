import { describe, expect, it } from 'vitest';
import {
  appendOutput,
  diffLabel,
  diffMark,
  entryAddress,
  MAX_OUTPUT_LINES,
  needsPassword,
  parseSshCommand,
  validAlias,
  type FileDiff,
} from './ssh';
import { factsLine } from '@/components/settings/RemoteHosts';

describe('parseSshCommand', () => {
  it('takes what follows the command', () => {
    expect(parseSshCommand('/ssh prod install nginx')).toBe('prod install nginx');
    expect(parseSshCommand('  /ssh\nwhat is on port 80?  ')).toBe('what is on port 80?');
  });

  it('is empty for the bare command and null for anything else', () => {
    expect(parseSshCommand('/ssh')).toBe('');
    expect(parseSshCommand('/sshd config')).toBeNull();
    expect(parseSshCommand('please /ssh prod')).toBeNull();
  });
});

describe('entryAddress', () => {
  it('reads as user@host with a port off 22', () => {
    const entry = {
      alias: 'prod',
      hostname: '203.0.113.10',
      user: 'adam',
      port: 2222,
      identity_file: null,
      added_by_kitty: true,
    };
    expect(entryAddress(entry, 'prod')).toBe('adam@203.0.113.10:2222');
    expect(entryAddress({ ...entry, port: 22, user: null }, 'prod')).toBe('203.0.113.10');
    expect(entryAddress(null, 'prod')).toBe('prod');
  });
});

describe('needsPassword', () => {
  it('asks only for a root script on a host whose sudo wants one', () => {
    expect(needsPassword({ as_root: true, sudo: 'password' })).toBe(true);
    expect(needsPassword({ as_root: false, sudo: 'password' })).toBe(false);
    expect(needsPassword({ as_root: true, sudo: 'nopasswd' })).toBe(false);
  });
});

describe('appendOutput', () => {
  it('keeps the last lines', () => {
    let lines: string[] = [];
    for (let i = 0; i < MAX_OUTPUT_LINES + 5; i++) lines = appendOutput(lines, String(i));
    expect(lines).toHaveLength(MAX_OUTPUT_LINES);
    expect(lines[0]).toBe('5');
    expect(lines[lines.length - 1]).toBe(String(MAX_OUTPUT_LINES + 4));
  });
});

describe('validAlias', () => {
  it('matches what the SSH config can name', () => {
    expect(validAlias('prod-1.web')).toBe(true);
    expect(validAlias('-prod')).toBe(false);
    expect(validAlias('pr od')).toBe(false);
    expect(validAlias('')).toBe(false);
  });
});

describe('factsLine', () => {
  it('says what the test found', () => {
    expect(factsLine(null)).toBe('Not tested yet');
    expect(
      factsLine({
        user: 'adam',
        os: 'Ubuntu 24.04 LTS',
        kernel: 'Linux 6.8',
        groups: [],
        has: ['apt-get', 'docker'],
        sudo_nopasswd: false,
        checked_at: '',
      })
    ).toBe('Ubuntu 24.04 LTS · as adam · Docker');
  });
});

describe('diffLabel', () => {
  const d = (status: FileDiff['status'], added = 0, removed = 0): FileDiff => ({
    name: 'a.conf',
    path: '/etc/a.conf',
    status,
    lines: [],
    added,
    removed,
  });
  it('says what the file would do', () => {
    expect(diffLabel(d('new', 1))).toBe('New file, 1 line');
    expect(diffLabel(d('new', 12))).toBe('New file, 12 lines');
    expect(diffLabel(d('changed', 3, 2))).toBe('+3 \u22122');
    expect(diffLabel(d('same'))).toBe('Unchanged');
    expect(diffLabel(d('unknown'))).toMatch(/cannot tell/);
  });
  it('marks lines as a patch does', () => {
    expect(diffMark('add')).toBe('+ ');
    expect(diffMark('del')).toBe('- ');
    expect(diffMark('same')).toBe('  ');
  });
});
