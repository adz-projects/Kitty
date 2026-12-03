import { DEFAULT_RESEARCH_TURNS, parseResearchCommand } from '@/lib/research';
import { parseScheduleCommand } from '@/lib/schedule';
import { parseSshCommand } from '@/lib/ssh';
import { DEFAULT_TIDY_TEXT, parseTidyCommand } from '@/lib/tidy';
import { useEffect, useRef, useState, type ReactNode } from 'react';
import { hasSomethingToSend, useChatStore } from '@/stores/chatStore';
import { parseCritiqueCommand, parseDebateCommand } from '@/stores/chat/messageUtils';
import { pastedFileKind, readAsDataUrl } from '@/lib/pasteFiles';
import { ipc, pickFiles } from '@/lib/ipc';
import { UploadIcon } from '@/components/icons/UploadIcon';
import { CameraIcon } from '@/components/icons/CameraIcon';
import { ImageIcon } from '@/components/icons/ImageIcon';
import { MicIcon } from '@/components/icons/MicIcon';
import { usePopoverPosition } from '@/lib/usePopoverPosition';
import { isAndroid } from '@/lib/platform';
import { modelAcceptsImages } from '@/lib/vision_models';
import {
  completeSlashCommand,
  isExactSlashCommand,
  matchSlashCommands,
  type SlashCommand,
} from '@/lib/slashCommands';
import { useEscapeLayer } from '@/hooks/useEscapeLayer';
import { useBackDismiss } from '@/hooks/useBackDismiss';

// Pastes larger than this (chat-only mode) collapse into a document attachment.
const PASTE_THRESHOLD = 500;
// Matches `.composer textarea`'s max-height in base.css — the textarea only
// gets a scrollbar once content actually grows past this cap.
const MAX_TEXTAREA_HEIGHT = 160;
const DEFAULT_PLACEHOLDER = 'Ask Kitty…';

/** Message composer: Enter sends, Shift+Enter inserts a newline. While a reply
    streams, sending is blocked and a Stop button cancels the turn. In chat-only
    mode, large pastes collapse into an inlined document attachment. Typing
    `/compact` compacts the chat (a local action, not a message); a message
    starting `/debate` is sent as a debate between personas on several models
    (`bigtiny::debate`).
    The recipe dropdown that used to live here went with the recipes feature:
    delegation is chosen by the model from an ordinary request now (see
    `bigtiny::specialists`), so there is no invocation syntax for the user to
    discover.

    `concluded` (chatStore's `sessionConcluded`, see `loadSession`) locks the
    composer entirely — this session's provider profile was deleted since it
    was last used, and there's no ACP mechanism to keep chatting on a
    provider Kitty can no longer restore. History still shows above; only
    new input is blocked. */
export function Composer({
  onSend,
  onStop,
  disabled,
  concluded,
  sendBlocked,
  spectating,
  footerControls,
}: {
  onSend: (
    text: string,
    opts?: {
      debate?: boolean;
      critique?: boolean;
      research?: { maxTurns: number | null };
      tidy?: boolean;
      schedule?: boolean;
      ssh?: boolean;
    }
  ) => void;
  onStop: () => void;
  disabled: boolean;
  concluded?: boolean;
  /** The specialist this window is watching, when it is a spectate window
      (`SubagentChip` -> `spectateSession`). Locks the composer exactly as
      `concluded` does, because the reason is the same shape: this transcript
      is readable but not writable. A delegate runs unattended and reports to
      the turn that spawned it, so a user turn typed in here would corrupt the
      report its parent is blocked on. */
  spectating?: string | null;
  /** Blocks submission without swapping the button to the Stop/streaming UI
      (unlike `disabled`, which implies a response is actively streaming) —
      used while the stack is still warming up at startup. */
  sendBlocked?: boolean;
  /** Optional per-session controls anchored inside the composer footer on
      desktop (model picker, reasoning effort, overflow menu). */
  footerControls?: ReactNode;
}) {
  // One flag for "input is closed", so a new reason cannot be added to the
  // placeholder and forgotten on the three `disabled` attributes below.
  const readOnly = concluded || !!spectating;
  const [text, setText] = useState('');
  // Slash-command suggestions: which one is highlighted, and the text they
  // were dismissed for (Escape), so they stay closed until it changes.
  const [slashIndex, setSlashIndex] = useState(0);
  const [slashDismissedFor, setSlashDismissedFor] = useState<string | null>(null);
  const [attachMenuOpen, setAttachMenuOpen] = useState(false);
  const {
    triggerRef: attachTriggerRef,
    popoverRef: attachPopoverRef,
    style: attachPopoverStyle,
  } = usePopoverPosition(attachMenuOpen, () => setAttachMenuOpen(false));
  const slashSuggestions = slashDismissedFor === text ? [] : matchSlashCommands(text, isAndroid());
  const slashOpen = slashSuggestions.length > 0 && !readOnly;
  const slashActive = Math.min(slashIndex, Math.max(0, slashSuggestions.length - 1));
  useEscapeLayer(slashOpen, () => setSlashDismissedFor(text));
  useBackDismiss(slashOpen, () => setSlashDismissedFor(text));
  useEscapeLayer(attachMenuOpen, () => setAttachMenuOpen(false));
  useBackDismiss(attachMenuOpen, () => setAttachMenuOpen(false));
  const chooseSlash = (command: SlashCommand) => {
    setText(completeSlashCommand(command));
    setSlashIndex(0);
    ref.current?.focus();
  };
  const ref = useRef<HTMLTextAreaElement>(null);
  const addPastedText = useChatStore((s) => s.addPastedText);
  const addDroppedPaths = useChatStore((s) => s.addDroppedPaths);
  const addPendingImage = useChatStore((s) => s.addPendingImage);
  const model = useChatStore((s) => s.model);
  const providerSupportsVision = useChatStore((s) => s.providerSupportsVision);
  const providerAcceptsImages = useChatStore((s) => s.providerAcceptsImages);
  const canAttachImages = modelAcceptsImages(model, providerSupportsVision, providerAcceptsImages);
  const compact = useChatStore((s) => s.compact);
  const stopPhase = useChatStore((s) => s.stopPhase);
  const forceStop = useChatStore((s) => s.forceStop);
  // Anything attached is a message on its own; text is optional then (#26).
  const hasAttachments = useChatStore(
    (s) => s.droppedFiles.length + s.attachments.length + s.pendingImages.length > 0
  );

  const resetTextareaHeight = () => {
    if (resizeRaf.current) cancelAnimationFrame(resizeRaf.current);
    if (!ref.current) return;
    ref.current.style.height = 'auto';
    ref.current.style.overflowY = 'hidden';
  };

  // Auto-grow the textarea to fit its content, capped at MAX_TEXTAREA_HEIGHT.
  // Coalesced into a single rAF so a burst of keystrokes forces at most one
  // layout per frame instead of a synchronous reflow inside every `onChange`
  // (which added perceptible typing latency on slower machines).
  const resizeRaf = useRef<number | null>(null);
  const scheduleResize = () => {
    if (resizeRaf.current) cancelAnimationFrame(resizeRaf.current);
    resizeRaf.current = requestAnimationFrame(() => {
      resizeRaf.current = null;
      const el = ref.current;
      if (!el) return;
      el.style.height = 'auto';
      el.style.height = `${Math.min(el.scrollHeight, MAX_TEXTAREA_HEIGHT)}px`;
      el.style.overflowY = el.scrollHeight > MAX_TEXTAREA_HEIGHT ? 'auto' : 'hidden';
    });
  };

  // Text shared into Kitty from another app lands here, once.
  const prefill = useChatStore((s) => s.composerPrefill);
  useEffect(() => {
    if (prefill === null) return;
    setText((t) =>
      t
        ? `${t}

${prefill}`
        : prefill
    );
    useChatStore.getState().setComposerPrefill(null);
    scheduleResize();
  }, [prefill]);

  // Cancel any pending resize frame on unmount.
  useEffect(
    () => () => {
      if (resizeRaf.current) cancelAnimationFrame(resizeRaf.current);
    },
    []
  );

  const submit = () => {
    const value = text.trim();
    const debate = parseDebateCommand(value);
    const critique = parseCritiqueCommand(value);
    const research = parseResearchCommand(value);
    const tidy = parseTidyCommand(value);
    const schedule = parseScheduleCommand(value);
    const ssh = isAndroid() ? null : parseSshCommand(value);
    if (ssh !== null) {
      // `/ssh` alone has nothing to do: the hint says what to add.
      if (!ssh || disabled || readOnly || sendBlocked) return;
      onSend(ssh, { ssh: true });
      setText('');
      resetTextareaHeight();
      return;
    }
    if (schedule !== null) {
      // `/schedule` alone has nothing to schedule: the hint says what to add.
      if (!schedule || disabled || readOnly || sendBlocked) return;
      onSend(schedule, { schedule: true });
      setText('');
      resetTextareaHeight();
      return;
    }
    if (tidy !== null) {
      if (disabled || readOnly || sendBlocked) return;
      onSend(tidy || DEFAULT_TIDY_TEXT, { tidy: true });
      setText('');
      resetTextareaHeight();
      return;
    }
    if (research !== null) {
      // `/deepresearch` alone has nothing to plan from: the hint says what to add.
      if (!research.brief || disabled || readOnly || sendBlocked) return;
      onSend(research.brief, { research: { maxTurns: research.maxTurns } });
      setText('');
      resetTextareaHeight();
      return;
    }
    if (critique !== null) {
      if (disabled || readOnly || sendBlocked) return;
      onSend(critique, { critique: true });
      setText('');
      resetTextareaHeight();
      return;
    }
    if (debate === null && !hasSomethingToSend(value, useChatStore.getState())) return;
    if (disabled || readOnly || sendBlocked) return;
    if (debate !== null) {
      onSend(debate, { debate: true });
      setText('');
      resetTextareaHeight();
      return;
    }
    // Manual context compaction — a local command, not a message to the
    // model. Exact-slug match only: a word-boundary check would still let a
    // user message like "/compactify the plan" trigger compaction and be
    // silently discarded instead of sent. Runs even while a turn is in
    // flight: the daemon's compaction compare-and-swap lock makes a
    // concurrent pass a safe no-op (`{compacted: false}`), so there's nothing
    // to block on here.
    if (value === '/compact') {
      void compact();
      setText('');
      resetTextareaHeight();
      return;
    }
    onSend(value);
    setText('');
    resetTextareaHeight();
  };

  // Files pasted from the clipboard (#27): an image attaches as an image, a
  // text file as an inlined document; anything else has no path to hand the
  // model, so it says to attach it with the button instead.
  const attachPastedFiles = async (files: File[]) => {
    const skipped: string[] = [];
    for (const file of files) {
      const kind = pastedFileKind(file);
      try {
        if (kind === 'image') addPendingImage(file.type, await readAsDataUrl(file));
        else if (kind === 'text') addPastedText(await file.text(), file.name);
        else skipped.push(file.name);
      } catch {
        skipped.push(file.name);
      }
    }
    if (skipped.length) {
      useChatStore.setState({
        warning: `Couldn't attach ${skipped.join(', ')} from the clipboard — use the attach button or drag it in instead.`,
      });
    }
  };

  // Button-triggered file attach — same pipeline as OS drag-drop (Round-5).
  const attachFiles = async () => {
    const paths = await pickFiles();
    if (paths.length) await addDroppedPaths(paths);
  };

  // Screenshot region capture (Feature 3): opens a full-desktop selection
  // overlay and, once the user drags a region, attaches the resulting crop
  // through the exact same pending-image pipeline a clipboard-pasted image
  // already uses (`addPendingImage`) — no separate attachment type needed.
  // Checked against the active model *before* opening the capture UI (not
  // just relying on `addPendingImage`'s own gate) so a doomed capture never
  // shows the full-screen overlay in the first place.
  const captureScreenshot = async () => {
    try {
      const shot = await ipc.captureScreenshotRegion();
      // Cancelled (Escape) — nothing to surface, same as declining a file picker.
      if (shot) addPendingImage(shot.mime, shot.data_url);
    } catch (e) {
      // A real failure, which used to be swallowed as if it were a cancel.
      useChatStore.setState({ error: `The screenshot failed: ${String(e)}` });
    }
  };

  const capturePhoto = async () => {
    try {
      const path = await ipc.capturePhoto();
      if (path) await addDroppedPaths([path]);
    } catch (e) {
      useChatStore.setState({ error: `The camera failed: ${String(e)}` });
    }
  };

  const attachPhotos = async () => {
    try {
      const paths = await ipc.pickMedia();
      if (paths.length) await addDroppedPaths(paths);
    } catch (e) {
      useChatStore.setState({ error: `Could not open photos: ${String(e)}` });
    }
  };

  const dictateVoice = async () => {
    try {
      const spoken = await ipc.startVoiceInput();
      if (spoken) {
        setText((prev) => (prev ? `${prev.trimEnd()} ${spoken}` : spoken));
        scheduleResize();
        ref.current?.focus();
      }
    } catch (e) {
      useChatStore.setState({ error: `Voice input failed: ${String(e)}` });
    }
  };

  const debating = !slashOpen && parseDebateCommand(text) !== null;
  const critiquing = !slashOpen && parseCritiqueCommand(text) !== null;
  const researching = !slashOpen && parseResearchCommand(text) !== null;
  const tidying = !slashOpen && parseTidyCommand(text) !== null;
  const scheduling = !slashOpen && parseScheduleCommand(text) !== null;
  const sshing = !slashOpen && !isAndroid() && parseSshCommand(text) !== null;

  return (
    <div className="composer">
      {slashOpen && (
        <ul className="slash-menu" role="listbox" aria-label="Commands">
          {slashSuggestions.map((c, i) => (
            <li
              key={c.name}
              role="option"
              aria-selected={i === slashActive}
              className={i === slashActive ? 'slash-item active' : 'slash-item'}
              // Keep focus in the textarea: a click must not blur it first.
              onMouseDown={(e) => e.preventDefault()}
              onMouseEnter={() => setSlashIndex(i)}
              onClick={() => chooseSlash(c)}
            >
              <span className="slash-name">/{c.name}</span>
              {c.args && <span className="slash-args muted">{c.args}</span>}
              <span className="slash-desc muted">{c.description}</span>
            </li>
          ))}
        </ul>
      )}
      {debating && (
        <div className="composer-hint" role="status">
          Debate: say who the personas are, how many rounds, and what the debate should examine.
          Attach or link the item under debate. The panel is set in Settings → Specialists.
        </div>
      )}
      {critiquing && (
        <div className="composer-hint" role="status">
          Critique: attach or paste the draft. Options: genre=op-ed, essay, academic, memo, proposal
          or other; stage=early, revising or polish; factcheck; sketches=off. You confirm the brief
          before the critique runs.
        </div>
      )}
      {researching && (
        <div className="composer-hint" role="status">
          Deep research: say what to research and what to produce. Add turns=N to set the budget
          (default {DEFAULT_RESEARCH_TURNS}: two research waves, a critique, the write-up). You
          approve the plan before it starts.
        </div>
      )}
      {sshing && (
        <div className="composer-hint" role="status">
          Server: name the server (if you have more than one) and say what to look at or change. The
          model looks around first; you approve its plan and every script before it runs.
        </div>
      )}
      {scheduling && (
        <div className="composer-hint" role="status">
          Schedule: say what the task should do and when (once, or every day, week or N hours). You
          approve the plan before it is saved; it then runs on its own.
        </div>
      )}
      {tidying && (
        <div className="composer-hint" role="status">
          Tidy: Kitty grades your chats and this chat's model proposes which to delete. Add what to
          keep or clear if you like. You approve the list, and nothing is read without your say-so.
        </div>
      )}
      <div className="composer-box">
        <textarea
          disabled={readOnly}
          ref={ref}
          rows={1}
          autoFocus={!isAndroid()}
          enterKeyHint={isAndroid() ? 'enter' : 'send'}
          value={text}
          placeholder={
            spectating
              ? `Watching ${spectating} — you can't reply to a specialist.`
              : concluded
                ? 'Chat concluded.'
                : DEFAULT_PLACEHOLDER
          }
          role="combobox"
          aria-expanded={slashOpen}
          aria-autocomplete="list"
          onChange={(e) => {
            setText(e.target.value);
            setSlashIndex(0);
            // Resize is coalesced into a rAF (see scheduleResize) so typing never
            // forces a synchronous reflow on the keystroke path.
            scheduleResize();
          }}
          onKeyDown={(e) => {
            // The command menu, while open, takes the arrows, Tab and Enter.
            // Enter completes a partly typed command; on a finished one (an
            // exact `/compact`) it falls through and acts as usual.
            if (slashOpen) {
              const n = slashSuggestions.length;
              if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
                e.preventDefault();
                setSlashIndex((slashActive + (e.key === 'ArrowDown' ? 1 : n - 1)) % n);
                return;
              }
              if (
                e.key === 'Tab' ||
                (e.key === 'Enter' && !e.shiftKey && !isExactSlashCommand(text))
              ) {
                e.preventDefault();
                chooseSlash(slashSuggestions[slashActive]);
                return;
              }
            }
            // Enter sends on desktop (Shift+Enter for a newline). On Android the
            // on-screen keyboard's Return key should start a new paragraph like
            // any other text field — there's no Shift chord on a touch keyboard —
            // so Enter falls through to the textarea's default newline and the
            // Send button is the only way to submit.
            if (!isAndroid() && e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              submit();
            }
          }}
          onPaste={(e) => {
            const files = Array.from(e.clipboardData.files);
            if (files.length > 0) {
              e.preventDefault();
              void attachPastedFiles(files);
              return;
            }
            const pasted = e.clipboardData.getData('text');
            if (pasted.length > PASTE_THRESHOLD) {
              e.preventDefault();
              addPastedText(pasted);
            }
          }}
        />
        <div className="composer-footer">
          <div className="composer-footer-left">
            {isAndroid() ? (
              <>
                <div style={{ position: 'relative' }}>
                  <button
                    ref={attachTriggerRef as React.Ref<HTMLButtonElement>}
                    type="button"
                    className="composer-attach"
                    onClick={() => setAttachMenuOpen((o) => !o)}
                    title="Attach photo or file"
                    aria-label="Attach photo or file"
                    aria-haspopup="menu"
                    aria-expanded={attachMenuOpen}
                    disabled={readOnly}
                  >
                    <UploadIcon />
                  </button>
                  {attachMenuOpen && (
                    <div
                      ref={attachPopoverRef}
                      className="mode-popover composer-attach-menu"
                      role="menu"
                      style={attachPopoverStyle}
                    >
                      {canAttachImages && (
                        <>
                          <button
                            type="button"
                            role="menuitem"
                            onClick={() => {
                              setAttachMenuOpen(false);
                              void capturePhoto();
                            }}
                          >
                            <CameraIcon />
                            <span>Take photo</span>
                          </button>
                          <button
                            type="button"
                            role="menuitem"
                            onClick={() => {
                              setAttachMenuOpen(false);
                              void attachPhotos();
                            }}
                          >
                            <ImageIcon />
                            <span>Photos &amp; media</span>
                          </button>
                        </>
                      )}
                      <button
                        type="button"
                        role="menuitem"
                        onClick={() => {
                          setAttachMenuOpen(false);
                          void attachFiles();
                        }}
                      >
                        <UploadIcon />
                        <span>Files &amp; documents</span>
                      </button>
                    </div>
                  )}
                </div>
                <button
                  type="button"
                  className="composer-attach"
                  onClick={() => void dictateVoice()}
                  title="Voice input"
                  aria-label="Voice input"
                  disabled={readOnly}
                >
                  <MicIcon />
                </button>
              </>
            ) : (
              <>
                <button
                  className="composer-attach"
                  onClick={() => void attachFiles()}
                  title="Attach files"
                  aria-label="Attach files"
                  disabled={readOnly}
                >
                  <UploadIcon />
                </button>
                {canAttachImages && (
                  <button
                    className="composer-attach"
                    onClick={() => void captureScreenshot()}
                    title="Capture a screenshot region"
                    aria-label="Capture a screenshot region"
                    disabled={readOnly}
                  >
                    <CameraIcon />
                  </button>
                )}
              </>
            )}
          </div>
          <div className="composer-footer-right">
            {footerControls}
            {disabled ? (
              stopPhase === 'forceable' ? (
                <button
                  className="composer-submit force-stop"
                  onClick={forceStop}
                  title="Force stop — reset now (Kitty may still be finishing in the background)"
                >
                  Force stop
                </button>
              ) : stopPhase === 'stopping' ? (
                <button className="composer-submit" disabled title="Waiting for Kitty to stop…">
                  Stopping…
                </button>
              ) : (
                <button
                  className="composer-submit"
                  onClick={onStop}
                  title="Stop the current response"
                >
                  Stop
                </button>
              )
            ) : (
              <button
                className="primary composer-submit"
                onClick={submit}
                disabled={(!text.trim() && !hasAttachments) || readOnly || sendBlocked}
              >
                Send
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
