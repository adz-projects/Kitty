import { useState, type ClipboardEvent, type KeyboardEvent } from 'react';

function EyeIcon({ open }: { open: boolean }) {
  if (open) {
    return (
      <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true">
        <path
          d="M1.5 8s2.5-4.2 6.5-4.2S14.5 8 14.5 8s-2.5 4.2-6.5 4.2S1.5 8 1.5 8Z"
          stroke="currentColor"
          strokeWidth="1.3"
          strokeLinejoin="round"
        />
        <circle cx="8" cy="8" r="2" stroke="currentColor" strokeWidth="1.3" />
      </svg>
    );
  }
  return (
    <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <path
        d="M2.5 2.5 13.5 13.5M6.6 6.7a2 2 0 0 0 2.7 2.7M4.4 4.6C2.6 5.8 1.5 8 1.5 8s2.5 4.2 6.5 4.2c1.2 0 2.3-.3 3.3-.9M6.7 3.9c.4-.1.9-.1 1.3-.1 4 0 6.5 4.2 6.5 4.2a11.3 11.3 0 0 1-1.9 2.3"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** Password/API-key input with a show/hide toggle so users can verify a pasted
    key without guessing on desktop or Android. */
export function SecretInput({
  id,
  value,
  placeholder,
  disabled,
  ariaLabel,
  onChange,
  onBlur,
  onPaste,
  onKeyDown,
  reveal = false,
  autoFocus = false,
}: {
  id?: string;
  /** Show the text regardless of the toggle (a pasted address is no secret). */
  reveal?: boolean;
  autoFocus?: boolean;
  value: string;
  placeholder?: string;
  disabled?: boolean;
  ariaLabel?: string;
  onChange: (value: string) => void;
  onBlur?: () => void;
  onPaste?: (e: ClipboardEvent<HTMLInputElement>) => void;
  onKeyDown?: (e: KeyboardEvent<HTMLInputElement>) => void;
}) {
  const [visible, setVisible] = useState(false);

  return (
    <div className="secret-input-wrap">
      <input
        id={id}
        type={visible || reveal ? 'text' : 'password'}
        autoFocus={autoFocus}
        autoComplete="off"
        spellCheck={false}
        value={value}
        placeholder={placeholder}
        disabled={disabled}
        aria-label={ariaLabel}
        onChange={(e) => onChange(e.target.value)}
        onBlur={onBlur}
        onPaste={onPaste}
        onKeyDown={onKeyDown}
      />
      <button
        type="button"
        className="icon-button secret-toggle-btn"
        onClick={() => setVisible((v) => !v)}
        disabled={disabled}
        aria-label={visible ? 'Hide API key' : 'Show API key'}
        title={visible ? 'Hide' : 'Show'}
      >
        <EyeIcon open={visible} />
      </button>
    </div>
  );
}
