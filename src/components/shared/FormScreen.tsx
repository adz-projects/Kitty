import { useContext, useEffect, useId, useRef, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { useBackDismiss } from '@/hooks/useBackDismiss';
import { useEscapeLayer } from '@/hooks/useEscapeLayer';
import { usePanGesture } from '@/hooks/usePanGesture';
import { canScrollHorizontally, settle } from '@/lib/gesture';
import { Modal } from './Modal';
import { SettingsLayersContext } from './settingsLayers';

/** How long the screen takes to slide away after a swipe (ms); the same time
    as `.settings-screen.settling` in base.css. */
const SLIDE_MS = 160;

const overflowX = (el: unknown) => getComputedStyle(el as Element).overflowX;

interface Props {
  title: string;
  children: ReactNode;
  onClose: () => void;
}

/** A form opened from a Settings page: a dialog on desktop, a screen of its
    own under the Settings tabs on Android.

    With `actions` it is a long form: on desktop it fills the page beside the
    Settings sidebar, which stays usable, scrolls between its title and the
    actions, and its children are `FormSection`s. */
export function FormScreen({ actions, ...props }: Props & { actions?: ReactNode }) {
  const layers = useContext(SettingsLayersContext);
  const children = actions ? (
    <>
      <div className="form-body">
        <div className="form-sections">{props.children}</div>
      </div>
      <div className="form-actions">{actions}</div>
    </>
  ) : (
    props.children
  );
  if (!layers || (layers.desktop && !actions)) {
    return <Modal {...props}>{children}</Modal>;
  }
  return createPortal(
    <Screen {...props} desktop={layers.desktop}>
      {children}
    </Screen>,
    layers.screens
  );
}

/** One part of a long form: what it is about on one side, its controls on the
    other (stacked where there is no room). */
export function FormSection({
  title,
  help,
  children,
}: {
  title: string;
  help?: ReactNode;
  children: ReactNode;
}) {
  const titleId = useId();
  return (
    <section className="form-section" aria-labelledby={titleId}>
      <div className="form-section-head">
        <h3 id={titleId}>{title}</h3>
        {help && <p className="muted">{help}</p>}
      </div>
      <div className="form-section-body">{children}</div>
    </section>
  );
}

/** Whether a rightward swipe starting at `target` goes back, rather than
    moving a slider or scrolling something sideways. */
function swipesBack(target: Element): boolean {
  if (target.closest('input[type="range"]')) return false;
  // A long value scrolled along inside its field.
  if (target.matches('input, textarea') && target.scrollLeft > 0) return false;
  if (window.getSelection()?.toString()) return false;
  return !canScrollHorizontally(target, 'right', overflowX);
}

/** Left by the back button, Escape, Android's Back and rightward swipe, or the
    form's own Save and Cancel. The page behind stays mounted, so it is where the
    user left it. */
function Screen({ title, children, onClose, desktop = false }: Props & { desktop?: boolean }) {
  const ref = useRef<HTMLDivElement>(null);
  const titleId = useId();

  useBackDismiss(true, onClose);
  useEscapeLayer(true, onClose);

  useEffect(() => {
    const previous = document.activeElement as HTMLElement | null;
    const page = ref.current?.closest('.settings-window')?.querySelector<HTMLElement>('main');
    if (page) page.inert = true;
    // On Android the screen, not its first field: that would open the keyboard.
    const field = desktop
      ? ref.current?.querySelector<HTMLElement>(
          '.form-body :is(input, select, textarea, button):not([disabled])'
        )
      : null;
    (field ?? ref.current)?.focus({ preventScroll: true });
    return () => {
      if (page) page.inert = false;
      previous?.focus?.({ preventScroll: true });
    };
  }, [desktop]);

  usePanGesture(ref, {
    axis: 'x',
    shouldStart: ({ target, dx }) => !desktop && dx > 0 && swipesBack(target),
    onMove: (delta) => {
      if (ref.current) ref.current.style.transform = `translateX(${Math.max(0, delta)}px)`;
    },
    onEnd: (delta, velocity) => {
      const screen = ref.current;
      if (!screen) return;
      const back = settle('open', -delta, -velocity, screen.offsetWidth || 1) === 'closed';
      screen.classList.add('settling');
      screen.style.transform = back ? 'translateX(100%)' : '';
      setTimeout(() => {
        screen.classList.remove('settling');
        // Gone already if Back or Save closed it while it slid.
        if (back && screen.isConnected) onClose();
      }, SLIDE_MS);
    },
  });

  return (
    <div
      ref={ref}
      className={desktop ? 'settings-screen settings-pane' : 'settings-screen'}
      role="dialog"
      aria-labelledby={titleId}
      tabIndex={-1}
    >
      <div className="settings-screen-head">
        <button type="button" className="icon-button" onClick={onClose} aria-label="Back">
          ‹
        </button>
        <h2 id={titleId}>{title}</h2>
      </div>
      {children}
    </div>
  );
}
