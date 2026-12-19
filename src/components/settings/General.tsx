import { useEffect, useRef, useState } from 'react';
import { useConfigDraft } from './useConfigDraft';
import { isAndroid } from '@/lib/platform';
import { ipc, pickFolder } from '@/lib/ipc';
import { accelerator } from '@/lib/accelerator';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import type { NotificationPrefs } from '@/lib/types';

/** Desktop notifications, one switch per event (they fire only while the
    overlay is hidden). */
const NOTIFICATION_EVENTS: { key: keyof NotificationPrefs; label: string }[] = [
  { key: 'approval_needed', label: 'A tool call needs approval' },
  { key: 'task_complete', label: 'A task completed' },
  { key: 'task_failed', label: 'A task failed' },
  { key: 'stack_degraded', label: 'The stack became degraded' },
];

/** General settings backed by app config. Tool approvals are decided per
    call (Settings → Tool permissions lists what is always allowed). */
export function General() {
  const { draft, update, save, saved, error } = useConfigDraft();
  const [moveNotice, setMoveNotice] = useState<string | null>(null);

  // A new chats folder: offer to bring the existing chat folders along (#51).
  // The old location stays known either way, so chats left there still work.
  const saveAndOfferMove = async () => {
    setMoveNotice(null);
    const changed = await save();
    if (!changed || !('default_context_folder' in changed)) return;
    try {
      const history = (await ipc.getConfig()).chats_roots_history ?? [];
      const from = history[history.length - 1];
      if (!from) return;
      const ok = await confirmDialog({
        title: 'Move your existing chats?',
        message: `Move the chat folders in ${from} to the new chats folder? Chats work either way; moving keeps them in one place.`,
        confirmLabel: 'Move them',
      });
      if (!ok) return;
      const moved = await ipc.moveChatFolders(from);
      setMoveNotice(`Moved ${moved} chat folder${moved === 1 ? '' : 's'}.`);
    } catch (e) {
      setMoveNotice(`Couldn't move the chat folders: ${String(e)}`);
    }
  };
  const [recordingToggle, setRecordingToggle] = useState(false);
  const [recordingClipboard, setRecordingClipboard] = useState(false);
  const [recordingOpenWindow, setRecordingOpenWindow] = useState(false);
  const [autostart, setAutostart] = useState(false);
  const [autostartError, setAutostartError] = useState<string | null>(null);
  // One ref per row, so entering record mode can focus the target input —
  // otherwise the recorded keystrokes were swallowed (nothing was focused).
  const toggleRef = useRef<HTMLInputElement>(null);
  const clipboardRef = useRef<HTMLInputElement>(null);
  const openWindowRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (recordingToggle) toggleRef.current?.focus();
  }, [recordingToggle]);
  useEffect(() => {
    if (recordingClipboard) clipboardRef.current?.focus();
  }, [recordingClipboard]);
  useEffect(() => {
    if (recordingOpenWindow) openWindowRef.current?.focus();
  }, [recordingOpenWindow]);

  useEffect(() => {
    // `get_autostart` is the HKCU Run key and is `#[cfg(desktop)]`-gated out
    // of the Android handler list entirely, so invoking it there isn't a
    // no-op — it rejects with "command not found". Skipped rather than
    // caught, so a real failure on desktop still surfaces.
    if (isAndroid()) return;
    void ipc.getAutostart().then(setAutostart);
  }, []);

  if (!draft) return <p className="muted">Loading…</p>;

  return (
    <section className="settings-section">
      <h1>General</h1>

      <label className="field">
        <span>Chats folder</span>
        <div className="row">
          <input
            value={draft.default_context_folder ?? ''}
            placeholder="%USERPROFILE%\\Documents\\Kitty"
            onChange={(e) => update({ default_context_folder: e.target.value || null })}
          />
          <button
            onClick={async () => {
              const dir = await pickFolder();
              if (dir) update({ default_context_folder: dir });
            }}
          >
            Browse…
          </button>
        </div>
        <small className="muted">
          Each chat gets its own working directory at{' '}
          <code>&lt;this&gt;/chats/&lt;chat-id&gt;</code>— that&apos;s where files a model creates
          for you are saved. Leave blank for the default, <code>~/Documents/Kitty</code>.
        </small>
      </label>

      {/* Desktop-only from here down. Neither describes anything Android can
          do: there is no overlay to summon and no OS-wide shortcut
          registration (D9/D23), and no login session to start with.
          Rendering them would be offering settings that cannot take effect. */}
      {!isAndroid() && (
        <>
          <div className="field">
            <span>Hotkeys</span>
            <small className="muted">
              Save to apply. The toggle hotkey summons the overlay; the others are optional.
            </small>
            <table className="settings-table hotkey-table">
              <thead>
                <tr>
                  <th>Action</th>
                  <th>Hotkey</th>
                  <th />
                </tr>
              </thead>
              <tbody>
                <tr>
                  <td>Toggle overlay</td>
                  <td>
                    <input
                      ref={toggleRef}
                      value={recordingToggle ? 'Press a shortcut…' : (draft.hotkeys[0] ?? '')}
                      readOnly={recordingToggle}
                      placeholder="Not set"
                      onChange={() => {}}
                      onKeyDown={(e) => {
                        if (!recordingToggle) return;
                        e.preventDefault();
                        const acc = accelerator(e);
                        if (acc) {
                          update({ hotkeys: [acc] });
                          setRecordingToggle(false);
                        }
                      }}
                    />
                  </td>
                  <td>
                    <div className="row">
                      <button onClick={() => setRecordingToggle((r) => !r)}>
                        {recordingToggle ? 'Cancel' : 'Record'}
                      </button>
                    </div>
                  </td>
                </tr>
                <tr>
                  <td>Clipboard</td>
                  <td>
                    <input
                      ref={clipboardRef}
                      value={
                        recordingClipboard ? 'Press a shortcut…' : (draft.clipboard_hotkey ?? '')
                      }
                      readOnly={recordingClipboard}
                      placeholder="Not set"
                      onChange={() => {}}
                      onKeyDown={(e) => {
                        if (!recordingClipboard) return;
                        e.preventDefault();
                        const acc = accelerator(e);
                        if (acc) {
                          update({ clipboard_hotkey: acc });
                          setRecordingClipboard(false);
                        }
                      }}
                    />
                  </td>
                  <td>
                    <div className="row">
                      <button onClick={() => setRecordingClipboard((r) => !r)}>
                        {recordingClipboard ? 'Cancel' : 'Record'}
                      </button>
                      <button
                        onClick={() => {
                          update({ clipboard_hotkey: null });
                          setRecordingClipboard(false);
                        }}
                        disabled={!draft.clipboard_hotkey}
                        title="Clear"
                      >
                        ✕
                      </button>
                    </div>
                  </td>
                </tr>
                <tr>
                  <td>Open new chat window</td>
                  <td>
                    <input
                      ref={openWindowRef}
                      value={
                        recordingOpenWindow ? 'Press a shortcut…' : (draft.open_window_hotkey ?? '')
                      }
                      readOnly={recordingOpenWindow}
                      placeholder="Not set"
                      onChange={() => {}}
                      onKeyDown={(e) => {
                        if (!recordingOpenWindow) return;
                        e.preventDefault();
                        const acc = accelerator(e);
                        if (acc) {
                          update({ open_window_hotkey: acc });
                          setRecordingOpenWindow(false);
                        }
                      }}
                    />
                  </td>
                  <td>
                    <div className="row">
                      <button onClick={() => setRecordingOpenWindow((r) => !r)}>
                        {recordingOpenWindow ? 'Cancel' : 'Record'}
                      </button>
                      <button
                        onClick={() => {
                          update({ open_window_hotkey: null });
                          setRecordingOpenWindow(false);
                        }}
                        disabled={!draft.open_window_hotkey}
                        title="Clear"
                      >
                        ✕
                      </button>
                    </div>
                  </td>
                </tr>
              </tbody>
            </table>
          </div>

          <label className="check">
            <input
              type="checkbox"
              checked={autostart}
              onChange={(e) => {
                // Read `checked` *before* awaiting, not after — confirmed real
                // bug: this is a controlled input, so React restores the DOM
                // checkbox to match `checked={autostart}` (still false) as soon
                // as the handler yields. Reading `e.target.checked` after the
                // IPC round-trip therefore read back the restored `false` and
                // set state to it, so the registry key was written correctly but
                // the checkbox snapped straight back to off — indistinguishable
                // from "the toggle doesn't work", and a second click then wrote
                // `false` and really did undo it.
                const next = e.target.checked;
                void ipc
                  .setAutostart(next)
                  .then(() => {
                    setAutostart(next);
                    setAutostartError(null);
                  })
                  .catch((err) => setAutostartError(String(err)));
              }}
            />
            <span>Start Kitty when I sign in</span>
          </label>
          {autostartError && <div className="chat-error">{autostartError}</div>}

          <div className="settings-subhead">
            <h2>Notifications</h2>
            <p className="muted">Shown only while the overlay is hidden.</p>
          </div>
          {NOTIFICATION_EVENTS.map((ev) => (
            <label className="check" key={ev.key}>
              <input
                type="checkbox"
                checked={draft.notifications?.[ev.key] ?? false}
                onChange={(e) =>
                  update({
                    notifications: { ...(draft.notifications ?? {}), [ev.key]: e.target.checked },
                  })
                }
              />
              <span>{ev.label}</span>
            </label>
          ))}
        </>
      )}

      <label className="check">
        <input
          type="checkbox"
          checked={draft.show_task_plans ?? false}
          onChange={(e) => update({ show_task_plans: e.target.checked })}
        />
        <span>Show task plans in the chat</span>
      </label>
      <small className="muted">
        On a task of several steps the model may write itself a plan and tick the steps off; Kitty
        keeps it on track either way. On, the plan shows as a checklist under the reply.
      </small>

      <div className="row">
        <button className="primary" onClick={() => void saveAndOfferMove()}>
          Save
        </button>
        {saved && <span className="muted">Saved.</span>}
        {moveNotice && <span className="muted">{moveNotice}</span>}
        {error && <span className="error">Couldn't save: {error}</span>}
      </div>
    </section>
  );
}
