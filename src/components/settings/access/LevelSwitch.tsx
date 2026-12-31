import { LEVEL_LABEL } from '@/lib/access';
import type { AccessLevel } from '@/lib/types';

/** On, Ask or Off, as one row of radio buttons. Levels not in `choices` are
    shown but cannot be picked, so every row lines up and says what it lacks. */
export function LevelSwitch({
  name,
  label,
  value,
  choices,
  unavailable,
  onChange,
}: {
  /** Unique on the page: the radio group's name. */
  name: string;
  label: string;
  value: AccessLevel | null;
  choices: AccessLevel[];
  /** Why a level that is not a choice is not one. */
  unavailable?: (level: AccessLevel) => string;
  onChange: (level: AccessLevel) => void;
}) {
  return (
    <div className="level-switch" role="radiogroup" aria-label={label}>
      {(['off', 'ask', 'on'] as const).map((level) => {
        const enabled = choices.includes(level);
        return (
          <label
            key={level}
            className={`level-option level-${level}${value === level ? ' selected' : ''}${
              enabled ? '' : ' disabled'
            }`}
            title={enabled ? undefined : unavailable?.(level)}
          >
            <input
              type="radio"
              name={name}
              checked={value === level}
              disabled={!enabled}
              onChange={() => onChange(level)}
            />
            {LEVEL_LABEL[level]}
          </label>
        );
      })}
    </div>
  );
}
