import { useEffect, useState } from 'react';
import { useRouteStore } from '@/stores/routeStore';
import { isAndroid } from '@/lib/platform';
import { trackViewportHeight } from '@/lib/viewport';
import { useBackDismiss } from '@/hooks/useBackDismiss';
import { ChatWorkspace } from '@/components/hub/ChatWorkspace';
import { MobileDrawer } from '@/components/hub/MobileDrawer';
import { SessionList } from '@/components/sessions/SessionList';
import { SettingsView } from '@/components/settings/SettingsView';
import { WizardView } from '@/components/wizard/WizardView';
import { ConfirmHost } from '@/components/shared/ConfirmDialog';
import { TitleBar } from '@/components/shared/TitleBar';
import { useStackStore } from '@/stores/stackStore';
import { drainIncoming } from '@/lib/incoming';
import { finishRestore, startResume } from '@/lib/resume';
import { ApprovalModal } from '@/components/chat/ApprovalModal';
import { useChatStore } from '@/stores/chatStore';
import { ContextMenu } from '@/components/shared/ContextMenu';
import { useFindStore } from '@/stores/findStore';
import { isFindKey } from '@/lib/contextMenu';

/** The hub window (docs/ANDROID.md §8.1): one window routing between chat,
    settings and setup, where there used to be three.
 *
 * Multiple hub instances can be open at once (D21) — `windows.rs` allocates
 * `chat-N` labels off the same bundle — and each is an independent viewer with
 * its own session, its own pinned model, and its own route. That independence
 * is why the route lives in a per-window zustand store rather than in Rust:
 * two hubs showing different things is the intended state, not drift.
 *
 * Chat stays mounted across route changes. `chatStore` owns the `chat://*`
 * subscriptions, so this is a display switch, not a teardown — but the
 * component is kept mounted anyway so scroll position and composer drafts
 * survive a trip to Settings, which store state alone would not preserve. */
export function App() {
  const view = useRouteStore((s) => s.view);
  const init = useRouteStore((s) => s.init);
  const goto = useRouteStore((s) => s.goto);
  const android = isAndroid();
  const sessionId = useChatStore((s) => s.sessionId);
  // The title bar's left-hand slot, which the chat route fills with its
  // actions (desktop only; Android has no title bar).
  const [titleBarSlot, setTitleBarSlot] = useState<HTMLDivElement | null>(null);
  const [searchSlot, setSearchSlot] = useState<HTMLDivElement | null>(null);

  useEffect(() => {
    void init();
  }, [init]);

  // Android: the last chat and the unsent messages, read back at once; the
  // chat itself opens when the engine is up, below.
  useEffect(() => {
    if (android) void startResume();
  }, [android]);

  // Android: shares into Kitty and tapped notifications (A2–A4), collected
  // once the engine is up (a share opens a new chat) and each time the app
  // comes back to the front.
  const stackOk = useStackStore((s) => s.status === 'ok');
  useEffect(() => {
    if (!android || !stackOk) return;
    // A share or a tapped notification says which chat to show; without one
    // it is the chat the user was in.
    void drainIncoming().then(finishRestore);
    const onVisible = () => {
      if (!document.hidden) void drainIncoming();
    };
    const onIncoming = () => void drainIncoming();
    document.addEventListener('visibilitychange', onVisible);
    window.addEventListener('kitty:incoming', onIncoming);
    window.addEventListener('focus', onIncoming);
    return () => {
      document.removeEventListener('visibilitychange', onVisible);
      window.removeEventListener('kitty:incoming', onIncoming);
      window.removeEventListener('focus', onIncoming);
    };
  }, [android, stackOk]);

  // Android only: the soft keyboard shrinks the *visual* viewport without
  // resizing the layout, so the app has to follow it by hand. See
  // `lib/viewport.ts`. Desktop windows resize properly and need nothing.
  useEffect(() => {
    if (!android) return;
    return trackViewportHeight();
  }, [android]);

  // With no tab bar, Back is how a phone gets from Settings to the chat. The
  // wizard is excluded on purpose: first run shouldn't offer a way out into a
  // half-configured app.
  useBackDismiss(android && (view === 'settings' || view === 'sessions'), () => goto('chat'));

  // Ctrl+F: find in the chat on screen. The browser's own find is off
  // (`context_menu.rs`); elsewhere (Settings, setup) it does nothing.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!isFindKey(e)) return;
      e.preventDefault();
      if (useRouteStore.getState().view === 'chat') useFindStore.getState().show();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  return (
    <>
      <TitleBar actionsRef={setTitleBarSlot} searchRef={setSearchSlot} />
      <div hidden={view !== 'chat'} className="hub-route">
        <ChatWorkspace titleBarSlot={titleBarSlot} searchSlot={searchSlot} />
      </div>
      {/* `sessions` is a full-page list for anything that routes to it. On
          desktop the list lives in the chat sidebar and on Android in the menu
          drawer, so neither navigates here themselves — but rendering nothing
          for a reachable route would be a worse failure than a redundant
          page. */}
      {view === 'sessions' && (
        <div className="sessions-route">
          <SessionList />
        </div>
      )}
      {view === 'settings' && <SettingsView />}
      {view === 'wizard' && <WizardView />}
      {android && <MobileDrawer />}
      <ConfirmHost />
      <ApprovalModal
        onScreenSessionId={view === 'chat' ? sessionId : null}
        canOpenChat={view === 'chat'}
      />
      <ContextMenu />
    </>
  );
}
