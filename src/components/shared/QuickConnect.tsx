import { useEffect, useMemo, useRef, useState } from 'react';
import { ipc } from '@/lib/ipc';
import type { LocalServer, ProviderProfile } from '@/lib/types';
import { detectPasted, KNOWN_SERVICES, nameForAddress, type KnownService } from '@/lib/key_detect';
import { defaultTrustedFor } from '@/components/settings/providers/providerUtils';
import { SecretInput } from './SecretInput';

/** What the user chose: the provider fields to apply, and the key (empty for
    a server that needs none). */
export interface QuickConnectChoice {
  patch: Pick<ProviderProfile, 'provider_type' | 'base_url' | 'name' | 'is_trusted'>;
  secret: string;
  /** Where this service hands out keys, for a "Get an API key" link. */
  keyUrl?: string;
  /** Kitty recognized the key (or the server) on its own, rather than the
      user picking the service from the list. */
  recognized: boolean;
}

function serviceChoice(
  service: KnownService,
  key: string,
  recognized: boolean
): QuickConnectChoice {
  return {
    patch: {
      provider_type: service.providerType,
      base_url: service.baseUrl(key),
      name: service.label,
      is_trusted: true,
    },
    secret: key,
    keyUrl: service.keyUrl,
    recognized,
  };
}

function addressChoice(
  providerType: 'ollama' | 'custom_openai',
  baseUrl: string,
  secret: string,
  name?: string
): QuickConnectChoice {
  return {
    patch: {
      provider_type: providerType,
      base_url: baseUrl,
      name: name ?? nameForAddress(providerType, baseUrl),
      is_trusted: defaultTrustedFor(providerType, baseUrl),
    },
    secret,
    recognized: true,
  };
}

/** "Paste an API key or a server address": the one field Add provider and the
    wizard open with. A key whose prefix names its service, or an address,
    is applied at once; any other key asks which service it is from (or for
    its server's address) — a key is never tried against a service it may
    not belong to. Model servers already answering on this computer are
    offered above the field. */
export function QuickConnect({
  onChoose,
  onClear,
  onManual,
  inputId = 'quick-connect-input',
}: {
  onChoose: (choice: QuickConnectChoice) => void;
  /** The field was emptied: whatever was applied no longer holds. */
  onClear: () => void;
  /** "Choose provider manually": the full form instead. */
  onManual: () => void;
  inputId?: string;
}) {
  const [text, setText] = useState('');
  const [servers, setServers] = useState<LocalServer[]>([]);
  const [picked, setPicked] = useState<string | null>(null);
  const [url, setUrl] = useState('');
  const [urlError, setUrlError] = useState('');
  const applied = useRef('');

  useEffect(() => {
    let live = true;
    void ipc
      .scanLocalServers()
      .then((list) => live && setServers(list))
      .catch(() => {});
    return () => {
      live = false;
    };
  }, []);

  const detection = useMemo(() => detectPasted(text), [text]);

  // A recognized key or an address is applied once per distinct paste.
  useEffect(() => {
    const t = text.trim();
    if (detection.kind === 'empty') {
      if (applied.current) onClear();
      applied.current = '';
      setPicked(null);
      return;
    }
    if (applied.current === t) return;
    if (detection.kind === 'service') {
      applied.current = t;
      onChoose(serviceChoice(detection.service, t, true));
    } else if (detection.kind === 'address') {
      applied.current = t;
      onChoose(addressChoice(detection.providerType, detection.baseUrl, ''));
    } else if (applied.current) {
      // Edited into a key Kitty cannot place: the last choice is stale.
      applied.current = '';
      setPicked(null);
      onClear();
    }
    // Callbacks change identity every render; only the paste matters here.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [text, detection]);

  const pickService = (service: KnownService) => {
    const t = text.trim();
    applied.current = t;
    setPicked(service.id);
    setUrlError('');
    onChoose(serviceChoice(service, t, false));
  };

  const connectUrl = () => {
    const d = detectPasted(url);
    if (d.kind !== 'address') {
      setUrlError('Enter the server address, like https://api.example.com/v1');
      return;
    }
    applied.current = text.trim();
    setPicked('url');
    onChoose(addressChoice(d.providerType, d.baseUrl, text.trim()));
  };

  const status = (() => {
    switch (detection.kind) {
      case 'service':
        return `Looks like a${/^[AEIOU]/.test(detection.service.label) ? 'n' : ''} ${detection.service.label} key`;
      case 'address':
        return 'A server address';
      case 'ask':
        return detection.shared
          ? 'Several services use keys starting with sk-'
          : "Kitty doesn't recognize this key";
      default:
        return null;
    }
  })();

  return (
    <div className="quick-connect">
      {servers.length > 0 && !text.trim() && (
        <div className="field">
          <span>Found on this computer</span>
          <div className="preset-chip-row">
            {servers.map((s) => (
              <button
                key={s.kind}
                type="button"
                className="filter-chip"
                onClick={() => {
                  setText(s.base_url);
                  applied.current = s.base_url;
                  onChoose(
                    addressChoice(
                      s.provider_type === 'ollama' ? 'ollama' : 'custom_openai',
                      s.base_url,
                      '',
                      s.label
                    )
                  );
                }}
              >
                {s.label} · {s.model_count} model{s.model_count === 1 ? '' : 's'}
              </button>
            ))}
          </div>
        </div>
      )}

      <div className="field">
        <div className="field-label-row">
          <label htmlFor={inputId}>Paste an API key or a server address</label>
          <button type="button" className="link field-help-link" onClick={onManual}>
            Choose provider manually
          </button>
        </div>
        <SecretInput
          id={inputId}
          value={text}
          autoFocus
          reveal={detection.kind === 'address'}
          placeholder="sk-ant-…, sk-or-…, or http://192.168.1.5:8080"
          onChange={setText}
        />
        {status && (
          <small className="muted" role="status">
            {status}
          </small>
        )}
      </div>

      {detection.kind === 'ask' && (
        <div className="field">
          <span>Which service is it from?</span>
          <div className="service-grid">
            {KNOWN_SERVICES.map((s) => (
              <button
                key={s.id}
                type="button"
                className={`filter-chip${
                  picked === s.id || (!picked && detection.suggested === s.id) ? ' active' : ''
                }`}
                onClick={() => pickService(s)}
              >
                {s.label}
              </button>
            ))}
          </div>
          <span className="service-or">Or its server address</span>
          <div className="row">
            <input
              aria-label="Server address"
              value={url}
              placeholder="https://api.example.com/v1"
              onChange={(e) => {
                setUrl(e.target.value);
                setUrlError('');
              }}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault();
                  connectUrl();
                }
              }}
            />
            <button type="button" onClick={connectUrl}>
              Use
            </button>
          </div>
          {urlError && <small className="error">{urlError}</small>}
        </div>
      )}
    </div>
  );
}
