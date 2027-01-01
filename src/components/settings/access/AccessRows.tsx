import { useEffect, useId, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { choices, googleAccountsOff, levelOf, shownLevel, unsaid, withLevel } from '@/lib/access';
import { accountKey } from '@/lib/google';
import type { AccessLevel, AccessOptions, AccessPolicy } from '@/lib/types';
import { WarningIcon } from '@/components/icons/WarningIcon';
import { LevelSwitch } from './LevelSwitch';

/** The rows and levels to choose among; `null` until they have loaded. */
export function useAccessOptions(): AccessOptions | null {
  const [options, setOptions] = useState<AccessOptions | null>(null);
  useEffect(() => {
    let live = true;
    void ipc
      .getAccessOptions()
      .then((o) => live && setOptions(o))
      .catch(() => {});
    return () => {
      live = false;
    };
  }, []);
  return options;
}

/** Said wherever levels are set while an engine from before an update is still
    running: it may not know them. */
export function EngineOutdatedNote({ options }: { options: AccessOptions }) {
  if (!options.engine_outdated) return null;
  return (
    <p className="muted trust-note" role="status">
      <WarningIcon /> An update to Kitty&apos;s engine is waiting. These permissions apply once it
      has restarted.
    </p>
  );
}

interface RowsProps {
  options: AccessOptions;
  /** The levels being edited. */
  value: AccessPolicy;
  /** For a setup: its provider's levels, which it can only make stricter. A
      row it leaves alone shows, and keeps following, the provider's. */
  limit?: AccessPolicy | null;
  onChange: (next: AccessPolicy) => void;
}

function Row({
  rowKey,
  label,
  help,
  canAsk,
  inactive,
  value,
  limit,
  onChange,
}: Pick<RowsProps, 'value' | 'limit' | 'onChange'> & {
  rowKey: string;
  label: string;
  help?: string;
  canAsk: boolean;
  /** Why the row does nothing now: greyed out, its level kept. */
  inactive?: string;
}) {
  const name = useId();
  const max = levelOf(limit, rowKey) ?? (limit ? unsaid(rowKey) : null);
  const pick = (level: AccessLevel) =>
    onChange(withLevel(value, rowKey, limit && level === max ? null : level));
  return (
    <div className={inactive ? 'access-row inactive' : 'access-row'} title={inactive}>
      <div className="access-row-text">
        <span className="access-row-label">{label}</span>
        {help && <small className="muted">{help}</small>}
      </div>
      <LevelSwitch
        name={name}
        label={label}
        value={shownLevel(value, limit, rowKey)}
        choices={inactive ? [] : choices(canAsk, limit ? max : null)}
        unavailable={(level) =>
          inactive ??
          (level === 'ask' && !canAsk
            ? 'This one is only on or off'
            : 'Its provider does not allow it')
        }
        onChange={pick}
      />
    </div>
  );
}

/** The capabilities of one group, one row each. Google's start with the
    accounts themselves; with all of those off, the rest is greyed out. */
export function CapabilityRows({ group, options, ...rest }: RowsProps & { group: string }) {
  const accounts = group === 'google' ? (options.google_accounts ?? []) : [];
  const inactive =
    group === 'google' && googleAccountsOff(options, rest.value, rest.limit)
      ? 'Switch on a Google account first'
      : undefined;
  return (
    <div className="access-rows">
      {group === 'google' && options.google_unknown && (
        <p className="muted">
          Kitty could not ask its engine for your accounts. Their switches stay as they are.
        </p>
      )}
      {accounts.map((a) => (
        <Row
          key={a.id}
          rowKey={accountKey(a.id)}
          label={`Use ${a.name}`}
          help={a.email}
          canAsk={false}
          {...rest}
        />
      ))}
      {options.capabilities
        .filter((c) => c.group === group)
        .map((c) => (
          <Row
            key={c.id}
            rowKey={c.id}
            label={c.label}
            help={c.help}
            canAsk={c.can_ask}
            inactive={inactive}
            {...rest}
          />
        ))}
    </div>
  );
}

/** The MCP servers the user added, one row each. */
export function ServerRows({ options, ...rest }: RowsProps) {
  if (options.servers === null) {
    return <p className="muted">Your MCP servers are listed here once Kitty has started.</p>;
  }
  if (options.servers.length === 0) {
    return (
      <p className="muted">
        You have not added any. When you do, Kitty asks which providers may use it.
      </p>
    );
  }
  return (
    <div className="access-rows">
      {options.servers.map((s) => (
        <Row
          key={s.id}
          rowKey={`server:${s.id}`}
          label={s.enabled ? s.name : `${s.name} (switched off)`}
          canAsk
          {...rest}
        />
      ))}
    </div>
  );
}

/** What to know about servers wherever their levels are set. */
export const SERVERS_HELP =
  'A server runs as its own program or service, so the file levels do not hold it back: one that ' +
  'works with files can reach whatever it was set up to reach.';
