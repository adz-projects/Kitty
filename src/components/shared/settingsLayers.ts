import { createContext } from 'react';

/** Where a form or dialog opened inside Settings is drawn: forms over the
    page, beside the sidebar (Android: under the tabs), dialogs above both (the
    page behind a form is inert, and a dialog left inside it would be too). */
export interface SettingsLayers {
  screens: HTMLElement;
  dialogs: HTMLElement;
  /** Desktop: only a long form takes the page over, short ones are dialogs. */
  desktop?: boolean;
}

export const SettingsLayersContext = createContext<SettingsLayers | null>(null);
