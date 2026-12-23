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
    own under the Settings tabs on Android. */
export function FormScreen(props: Props) {
  const layers = useContext(SettingsLayersContext);
  if (!layers) return <Modal {...props} />;
  return createPortal(<Screen {...props} />, layers.screens);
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

/** Left by the back button, Android's Back, a rightward swipe, or the form's
    own Save and Cancel. The page behind stays mounted, so it is where the
    user left it. */
function Screen({ title, children, onClose }: Props) {
  const ref = useRef<HTMLDivElement>(null);
  const titleId = useId();

  useBackDismiss(true, onClose);
  useEscapeLayer(true, onClose);

  useEffect(() => {
    const previous = document.activeElement as HTMLElement | null;
    const page = ref.current?.closest('.settings-window')?.querySelector<HTMLElement>('main');
    if (page) page.inert = true;
    // The screen, not its first field: that would open the keyboard.
    ref.current?.focus({ preventScroll: true });
    return () => {
      if (page) page.inert = false;
      previous?.focus?.({ preventScroll: true });
    };
  }, []);

  usePanGesture(ref, {
    axis: 'x',
    shouldStart: ({ target, dx }) => dx > 0 && swipesBack(target),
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
      className="settings-screen"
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
