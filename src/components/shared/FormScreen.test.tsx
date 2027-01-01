import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Dialog } from './Dialog';
import { FormScreen } from './FormScreen';
import { SettingsLayersContext } from './settingsLayers';

const WIDTH = 400;

function touch(type: string, target: Element, x: number, y: number) {
  const e = new Event(type, { bubbles: true, cancelable: true });
  Object.assign(e, { touches: type === 'touchend' ? [] : [{ clientX: x, clientY: y }] });
  target.dispatchEvent(e);
}

/** A slow drag, so distance decides and not speed. */
function drag(target: Element, dx: number, dy = 0) {
  let now = 0;
  const clock = vi.spyOn(performance, 'now').mockImplementation(() => now);
  touch('touchstart', target, 100, 100);
  for (let i = 1; i <= 10; i++) {
    now += 100;
    touch('touchmove', target, 100 + (dx * i) / 10, 100 + (dy * i) / 10);
  }
  touch('touchend', target, 0, 0);
  clock.mockRestore();
  act(() => void vi.advanceTimersByTime(500));
}

describe('FormScreen', () => {
  let root: Root;
  let page: HTMLElement;
  let screens: HTMLElement;
  let dialogs: HTMLElement;
  const onClose = vi.fn();

  beforeEach(() => {
    vi.useFakeTimers();
    onClose.mockClear();
    document.body.innerHTML =
      '<div class="settings-window"><main></main><div id="s"></div><div id="d"></div></div>';
    page = document.querySelector('main')!;
    screens = document.querySelector('#s')!;
    dialogs = document.querySelector('#d')!;
    root = createRoot(page);
  });
  afterEach(() => {
    act(() => root.unmount());
    vi.useRealTimers();
  });

  const form = (
    <FormScreen title="Edit provider" onClose={onClose}>
      <input id="name" />
      <input id="slider" type="range" />
    </FormScreen>
  );
  const renderScreen = () => {
    act(() =>
      root.render(
        <SettingsLayersContext.Provider value={{ screens, dialogs }}>
          {form}
        </SettingsLayersContext.Provider>
      )
    );
    const screen = screens.querySelector<HTMLElement>('.settings-screen')!;
    Object.defineProperty(screen, 'offsetWidth', { value: WIDTH });
    return screen;
  };

  it('is a dialog where Settings has no screens (desktop)', () => {
    act(() => root.render(form));
    expect(page.querySelector('.modal')).not.toBeNull();
    expect(document.querySelector('.settings-screen')).toBeNull();
  });

  it('is a screen on Android, with the page behind it inert until it closes', () => {
    expect(renderScreen().textContent).toContain('Edit provider');
    expect(document.querySelector('.modal')).toBeNull();
    expect(page.inert).toBe(true);
    act(() => root.render(null));
    expect(page.inert).toBe(false);
  });

  it('on desktop a long form covers the page, and a short one is a dialog', () => {
    const show = (actions?: ReactNode) =>
      act(() =>
        root.render(
          <SettingsLayersContext.Provider value={{ screens, dialogs, desktop: true }}>
            <FormScreen title="Edit provider" onClose={onClose} actions={actions}>
              <input id="name" />
            </FormScreen>
          </SettingsLayersContext.Provider>
        )
      );
    show(<button>Save</button>);
    expect(screens.querySelector('.settings-pane')?.textContent).toContain('Save');
    expect(document.querySelector('.modal')).toBeNull();
    expect(page.inert).toBe(true);
    expect(document.activeElement?.id).toBe('name');
    show();
    expect(dialogs.querySelector('.modal')).not.toBeNull();
    expect(screens.childElementCount).toBe(0);
    expect(page.inert).toBe(false);
  });

  it('goes back from its back button', () => {
    const screen = renderScreen();
    act(() => screen.querySelector<HTMLElement>('[aria-label="Back"]')!.click());
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('goes back on a rightward swipe, also one that starts on a field', () => {
    drag(renderScreen().querySelector('#name')!, WIDTH * 0.6);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('stays for a short, leftward or vertical drag, and for a slider', () => {
    const screen = renderScreen();
    drag(screen, WIDTH * 0.2);
    drag(screen, -WIDTH * 0.6);
    drag(screen, 20, 300);
    drag(screen.querySelector('#slider')!, WIDTH * 0.6);
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.style.transform).toBe('');
  });

  it('draws a dialog outside the inert page', () => {
    act(() =>
      root.render(
        <SettingsLayersContext.Provider value={{ screens, dialogs }}>
          <Dialog title="Sure?" onClose={onClose}>
            <button>OK</button>
          </Dialog>
        </SettingsLayersContext.Provider>
      )
    );
    expect(dialogs.querySelector('.modal')).not.toBeNull();
    expect(page.querySelector('.modal')).toBeNull();
  });
});
