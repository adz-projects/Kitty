import { describe, expect, it } from 'vitest';
import { cartridgeSlashCommands } from './cartridges';
import { CATALOG } from './cartridges.fixture';
import {
  completeSlashCommand,
  isExactSlashCommand,
  matchSlashCommands,
  SLASH_COMMANDS,
} from './slashCommands';

const ENGINE = cartridgeSlashCommands(CATALOG);
const names = (text: string) => matchSlashCommands(text, false, ENGINE).map((c) => c.name);

describe('matchSlashCommands', () => {
  it('offers the engine commands, then Kitty’s, for a bare slash', () => {
    expect(names('/')).toEqual(['critique', 'deepresearch', ...SLASH_COMMANDS.map((c) => c.name)]);
  });

  it('offers only Kitty’s own until the engine has answered', () => {
    expect(matchSlashCommands('/').map((c) => c.name)).toEqual(SLASH_COMMANDS.map((c) => c.name));
  });

  it('narrows as the command word is typed, ignoring case', () => {
    expect(names('/d')).toEqual(['deepresearch', 'debate']);
    expect(names('/De')).toEqual(['deepresearch', 'debate']);
    expect(names('/dee')).toEqual(['deepresearch']);
    expect(names('/c')).toEqual(['critique', 'compact']);
    expect(names('/compact')).toEqual(['compact']);
  });

  it('offers /tidy on Android as well as desktop', () => {
    expect(matchSlashCommands('/t', true, ENGINE).map((c) => c.name)).toEqual(['tidy']);
  });

  it('stops once the command word ends, or for anything else', () => {
    expect(names('/debate ')).toEqual([]);
    expect(names('/debate three personas')).toEqual([]);
    expect(names('/zzz')).toEqual([]);
    expect(names('hello /d')).toEqual([]);
    expect(names(' /d')).toEqual([]);
    expect(names('')).toEqual([]);
    expect(names('/path/to/file')).toEqual([]);
  });
});

describe('completing', () => {
  it('leaves room for text only where the command takes it', () => {
    const by = (n: string) => [...ENGINE, ...SLASH_COMMANDS].find((c) => c.name === n)!;
    expect(completeSlashCommand(by('deepresearch'))).toBe('/deepresearch ');
    expect(completeSlashCommand(by('compact'))).toBe('/compact');
  });

  it('knows a finished command name, the engine’s included', () => {
    expect(isExactSlashCommand('/compact')).toBe(true);
    expect(isExactSlashCommand('/comp')).toBe(false);
    expect(isExactSlashCommand('/compact ')).toBe(false);
    expect(isExactSlashCommand('/critique', ENGINE)).toBe(true);
    expect(isExactSlashCommand('/critique')).toBe(false);
  });
});
