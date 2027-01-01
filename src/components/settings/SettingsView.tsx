import { Fragment, useEffect, useMemo, useRef, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { useRouteStore } from '@/stores/routeStore';
import { isAndroid } from '@/lib/platform';
import { KittyIcon } from '@/components/icons/KittyIcon';
import { SettingsLayersContext } from '@/components/shared/settingsLayers';
import { Google } from '@/components/settings/Google';
import { General } from '@/components/settings/General';
import { Providers } from '@/components/settings/Providers';
import { Setups } from '@/components/settings/Setups';
import { HelperModels } from '@/components/settings/HelperModels';
import { McpServers } from '@/components/settings/McpServers';
import { Appearance } from '@/components/settings/Appearance';
import { Advanced } from '@/components/settings/Advanced';
import { AdaptivePathway } from '@/components/settings/AdaptivePathway';
import { Memorabilia } from '@/components/settings/Memorabilia';
import { ScheduledTasks } from '@/components/settings/ScheduledTasks';
import { Specialists } from '@/components/settings/Specialists';
import { ToolPermissions } from '@/components/settings/ToolPermissions';
import { RemoteHosts } from '@/components/settings/RemoteHosts';

function sectionLabels(): Record<string, string> {
  return {
    general: 'General',
    providers: 'Providers',
    setups: 'Models',
    local_models: 'Helper models',
    mcp_servers: 'MCP servers',
    google: 'Google',
    tool_permissions: 'Tool permissions',
    remote_hosts: 'Remote hosts',
    scheduled_tasks: 'Scheduled tasks',
    specialists: 'Specialists',
    adaptive_pathway: 'Adaptive Pathway',
    memorabilia: 'Memorabilia',
    appearance: 'Appearance',
    advanced: 'Advanced',
  };
}

/** Three groups, in nav order (settings IA overhaul). Graph Health is a
    section of Adaptive Pathway rather than a tab of its own. Helper Models is
    always present: it's where the optional memory and summarizer models are
    downloaded. */
function buildGroups(): { label: string; sections: string[] }[] {
  return [
    {
      label: 'Essentials',
      // Notifications live in General (desktop only): on Android the system
      // Settings app owns per-channel control.
      sections: [
        // General is desktop-only: on Android everything in it is either
        // desktop-only (hotkeys/clipboard/autostart) or relocated — the chats
        // folder defaults to app-private storage, and "Clear all chat history"
        // moves to Advanced. Rendering an almost-empty General is just clutter.
        ...(isAndroid() ? [] : ['general']),
        'providers',
        'setups',
        'local_models',
        'appearance',
      ],
    },
    {
      label: 'Automation & extensions',
      sections: [
        'mcp_servers',
        'google',
        'tool_permissions',
        'scheduled_tasks',
        'specialists',
        // `/ssh` drives the OpenSSH client, which Android cannot run.
        ...(isAndroid() ? [] : ['remote_hosts']),
      ],
    },
    {
      label: 'Advanced',
      sections: ['advanced', 'adaptive_pathway', ...(isAndroid() ? [] : ['memorabilia'])],
    },
  ];
}

export function SettingsView() {
  // Deep-link target comes from the route, not from this component's own IPC:
  // `routeStore` owns both the `route://goto` subscription and the one-shot
  // initial read, so a "Fix this" button that opens Settings and a tab switch
  // that lands on it go through exactly one path. Local `section` state layers
  // the user's own clicks on top of whatever the route asked for.
  const routedSection = useRouteStore((s) => s.settingsSection);
  const routedHighlight = useRouteStore((s) => s.settingsHighlight);
  const goto = useRouteStore((s) => s.goto);
  // General doesn't exist on Android (removed above), so it can't be the
  // default landing section there — start on Providers instead.
  const [section, setSection] = useState<string>(
    routedSection ?? (isAndroid() ? 'providers' : 'general')
  );
  const [highlight, setHighlight] = useState<string | null>(routedHighlight);
  const [recoveryNotice, setRecoveryNotice] = useState<string | null>(null);
  const navRef = useRef<HTMLElement>(null);
  // Android: forms open as screens under the tabs (`FormScreen`).
  const [screens, setScreens] = useState<HTMLElement | null>(null);
  const [dialogs, setDialogs] = useState<HTMLElement | null>(null);
  const layers = useMemo(
    () => (screens && dialogs ? { screens, dialogs } : null),
    [screens, dialogs]
  );
  const [navFade, setNavFade] = useState<'none' | 'left' | 'right' | 'both'>('none');

  useEffect(() => {
    const nav = navRef.current;
    if (!nav) return;
    const syncFade = () => {
      const overflow = nav.scrollWidth - nav.clientWidth;
      if (overflow <= 2) {
        setNavFade('none');
        return;
      }
      const atLeft = nav.scrollLeft <= 2;
      const atRight = nav.scrollLeft >= overflow - 2;
      setNavFade(atLeft ? 'right' : atRight ? 'left' : 'both');
    };
    syncFade();
    nav.addEventListener('scroll', syncFade, { passive: true });
    window.addEventListener('resize', syncFade);
    return () => {
      nav.removeEventListener('scroll', syncFade);
      window.removeEventListener('resize', syncFade);
    };
  }, []);

  useEffect(() => {
    const activeBtn = navRef.current?.querySelector<HTMLButtonElement>('button.active');
    activeBtn?.scrollIntoView({ behavior: 'smooth', inline: 'center', block: 'nearest' });
  }, [section]);

  useEffect(() => {
    void ipc.getConfigRecoveryNotice().then((msg) => {
      if (msg) setRecoveryNotice(msg);
    });
  }, []);

  // Follow later deep links. Guarded on a non-null section so a plain
  // "open Settings" doesn't yank the user off whichever tab they just picked.
  useEffect(() => {
    if (!routedSection) return;
    setSection(routedSection);
    setHighlight(routedHighlight);
  }, [routedSection, routedHighlight]);

  const groups = buildGroups();
  const labels = sectionLabels();

  return (
    <div className="settings-window">
      {recoveryNotice && (
        <div className="settings-recovery-notice" role="alert">
          <span>{recoveryNotice}</span>
          <button type="button" onClick={() => setRecoveryNotice(null)} aria-label="Dismiss">
            ×
          </button>
        </div>
      )}
      <nav ref={navRef} className="settings-nav" data-nav-fade={navFade}>
        {/* The mark doubles as the way out. Settings used to be its own
            window, so closing it was the window chrome's job; as a route it
            still needs an escape hatch or a desktop user is stranded with no
            path back to their conversation.
            This carried the logo alone for a while, on the theory that
            click-the-logo-to-go-home is a convention strong enough not to need
            labelling. It isn't here: the logo is also just the app's mark at
            the top of a nav, which reads as decoration rather than a control,
            and the only hint otherwise was a tooltip you had to hover to find.
            Android leads the horizontal nav row with a back chevron instead —
            the phone-native shape for "out of here", next to the system Back
            gesture that does the same thing (`App.tsx`). */}
        <button
          className="settings-nav-home"
          onClick={() => goto('chat')}
          title="Back to chat"
          aria-label="Back to chat"
        >
          {isAndroid() ? (
            <>
              <span aria-hidden="true">‹</span>
              <span>Chat</span>
            </>
          ) : (
            <>
              <KittyIcon />
              <span>Return to chat</span>
            </>
          )}
        </button>
        {groups.map((g) => (
          <Fragment key={g.label}>
            <div className="settings-nav-group-label">{g.label}</div>
            {g.sections.map((id) => (
              <button
                key={id}
                className={id === section ? 'active' : ''}
                onClick={() => {
                  setSection(id);
                  setHighlight(null);
                }}
              >
                {labels[id]}
              </button>
            ))}
          </Fragment>
        ))}
      </nav>
      <SettingsLayersContext.Provider value={layers}>
        <main className="settings-main">
          {section === 'general' && <General />}
          {section === 'providers' && <Providers highlight={highlight} />}
          {section === 'setups' && <Setups highlight={highlight} />}
          {section === 'local_models' && <HelperModels />}
          {section === 'mcp_servers' && <McpServers />}
          {section === 'google' && <Google />}
          {section === 'tool_permissions' && <ToolPermissions />}
          {section === 'remote_hosts' && <RemoteHosts />}
          {section === 'scheduled_tasks' && <ScheduledTasks />}
          {section === 'specialists' && <Specialists />}
          {section === 'adaptive_pathway' && <AdaptivePathway />}
          {section === 'memorabilia' && <Memorabilia />}
          {section === 'appearance' && <Appearance />}
          {section === 'advanced' && <Advanced />}
        </main>
      </SettingsLayersContext.Provider>
      {isAndroid() && (
        <>
          <div ref={setScreens} className="settings-screens" />
          <div ref={setDialogs} />
        </>
      )}
    </div>
  );
}
