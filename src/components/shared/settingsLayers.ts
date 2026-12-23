import { createContext } from 'react';

/** Where a form or dialog opened inside Settings is drawn on Android: forms
    as a screen under the tabs, dialogs above both (the page behind a screen
    is inert, and a dialog left inside it would be too). Null on desktop. */
export interface SettingsLayers {
  screens: HTMLElement;
  dialogs: HTMLElement;
}

export const SettingsLayersContext = createContext<SettingsLayers | null>(null);
