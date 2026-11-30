import { useEffect, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { resolveThemeStyle, SYSTEM_THEME } from '@/lib/theme';
import { useConfigDraft } from './useConfigDraft';
import { isAndroid } from '@/lib/platform';

/** Appearance: theme (built-in + user CSS) and built-in style. */
export function Appearance() {
  const { draft, update, save, saved, error } = useConfigDraft();
  const [themes, setThemes] = useState<{ builtins: string[]; user: string[] }>({
    builtins: ['light', 'dark'],
    user: [],
  });
  const [importError, setImportError] = useState<string | null>(null);
  const android = isAndroid();

  const loadThemes = () => void ipc.listThemes().then(setThemes);
  useEffect(loadThemes, []);

  const importTheme = async () => {
    setImportError(null);
    try {
      const name = await ipc.importUserTheme();
      if (!name) return;
      await ipc.listThemes().then(setThemes);
      update({ theme: name });
    } catch (e) {
      setImportError(String(e));
    }
  };

  if (!draft) return <p className="muted">Loading…</p>;

  const isBuiltinTheme =
    draft.theme === SYSTEM_THEME ||
    draft.theme === 'default' ||
    themes.builtins.includes(draft.theme);

  return (
    <section className="settings-section">
      <h1>Appearance</h1>

      <label className="field">
        <span>Theme</span>
        <div className="row">
          <select value={draft.theme} onChange={(e) => update({ theme: e.target.value })}>
            {/* Outside the built-in group because it isn't a stylesheet — it
                resolves to `light` or `dark` from the OS preference (D16). */}
            <option value={SYSTEM_THEME}>Match system</option>
            <optgroup label="Built-in">
              {themes.builtins.map((t) => (
                <option key={t} value={t}>
                  {t}
                </option>
              ))}
            </optgroup>
            {themes.user.length > 0 && (
              <optgroup label="Custom (themes folder)">
                {themes.user.map((t) => (
                  <option key={t} value={t}>
                    {t}
                  </option>
                ))}
              </optgroup>
            )}
          </select>
          {android ? (
            <>
              <button onClick={() => void importTheme()}>Import theme (.css)…</button>
              <button onClick={loadThemes}>Refresh</button>
            </>
          ) : (
            <>
              <button onClick={() => void ipc.openThemesFolder()}>Open themes folder</button>
              <button onClick={loadThemes}>Refresh</button>
            </>
          )}
        </div>
        {importError && (
          <small className="error" role="alert">
            {importError}
          </small>
        )}
        <small className="muted">
          {android
            ? 'Import a .css file of custom properties (themes/README.md) to add it to this list.'
            : 'Drop a .css file of custom properties into the themes folder — see themes/README.md for the contract.'}
        </small>
      </label>

      <label className="field">
        <span>Style</span>
        <select
          value={resolveThemeStyle(draft.theme_style)}
          onChange={(e) => update({ theme_style: e.target.value })}
          disabled={!isBuiltinTheme}
        >
          <option value="classic">Classic (warm paper &amp; walnut)</option>
          <option value="modern">Modern (monochrome, emerald)</option>
          <option value="cli">80s CLI (P39 phosphor, monospace)</option>
        </select>
        <small className="muted">
          {isBuiltinTheme
            ? 'Palette and typography for built-in Light and Dark (including Match system).'
            : 'Applies only to built-in themes; custom CSS files control their own palette.'}
        </small>
      </label>

      <div className="row">
        <button className="primary" onClick={() => void save()}>
          Save &amp; apply
        </button>
        {saved && <span className="muted">Saved.</span>}
        {error && <span className="error">Couldn't save: {error}</span>}
      </div>
    </section>
  );
}
