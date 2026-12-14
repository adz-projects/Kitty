// The composer's slash commands, and which to suggest while one is typed.
// Pure, so what the menu offers is tested without a window. Each command's
// own parsing lives with it (`parseDebateCommand`, `parseCartridgeCommand`,
// the composer's exact `/compact`); this is only the catalog the suggestion
// menu draws from. The engine's cartridge commands (`/critique`,
// `/deepresearch`, ...) come from the engine and are passed in.

export interface SlashCommand {
  /** Without the slash. */
  name: string;
  /** What follows the command, shown after its name. Empty: nothing. */
  args: string;
  /** One line on what it does. */
  description: string;
  /** Whether it takes text after it: completing it then adds a space. */
  takesText: boolean;
  /** Offered on desktop only. */
  desktopOnly?: boolean;
}

/** Kitty's own commands. The engine's come first in the menu. */
export const SLASH_COMMANDS: SlashCommand[] = [
  {
    name: 'debate',
    args: 'personas, rounds, and what to examine',
    description: 'Personas debate, each on its own model; this chat moderates.',
    takesText: true,
  },
  {
    name: 'schedule',
    args: 'what to do, and when',
    description: 'Set up a task that runs later or on a repeat. You approve the plan first.',
    takesText: true,
  },
  {
    name: 'ssh',
    args: '[server] what to do there',
    description:
      'Inspect a server and change it with scripts. You approve the plan and each script.',
    takesText: true,
    desktopOnly: true,
  },
  {
    name: 'tidy',
    args: '[what to keep or clear]',
    description: 'Suggest old chats to delete. You approve the list first.',
    takesText: true,
  },
  {
    name: 'compact',
    args: '',
    description: "Fold this chat's older messages into memory to free up context.",
    takesText: false,
  },
];

/** The commands to suggest for `text`: while it is a slash followed only by
    the start of a command word, every command beginning with that word,
    case-insensitively. Nothing once a space is typed (the command's own hint
    takes over) or for text that is not a command at all. */
export function matchSlashCommands(
  text: string,
  android = false,
  engine: SlashCommand[] = []
): SlashCommand[] {
  const m = /^\/([A-Za-z]*)$/.exec(text);
  if (!m) return [];
  const typed = m[1].toLowerCase();
  return allCommands(engine).filter(
    (c) => c.name.toLowerCase().startsWith(typed) && !(android && c.desktopOnly)
  );
}

/** The engine's commands, then Kitty's, without a Kitty command the engine
    also has. */
function allCommands(engine: SlashCommand[]): SlashCommand[] {
  const names = new Set(engine.map((c) => c.name));
  return [...engine, ...SLASH_COMMANDS.filter((c) => !names.has(c.name))];
}

/** The composer text after choosing `command`. */
export function completeSlashCommand(command: SlashCommand): string {
  return `/${command.name}${command.takesText ? ' ' : ''}`;
}

/** Whether `text` is already exactly a command name, so Enter should act on
    it rather than complete it. */
export function isExactSlashCommand(text: string, engine: SlashCommand[] = []): boolean {
  return allCommands(engine).some((c) => text === `/${c.name}`);
}
