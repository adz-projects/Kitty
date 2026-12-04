import { useState } from 'react';
import { isAndroid } from '@/lib/platform';
import { ModelDownloadCard } from './ModelDownloadCard';

/** Combined local helper models step for both Android and Desktop.
 *
 * - Android: shows the optional memory embedder only (D18: no local generative
 *   summarizer runs on Android).
 * - Desktop: shows the optional memory embedder (when adaptive-pathway is
 *   enabled) AND the recommended local summarizer together in one step, cutting
 *   onboarding from two separate download screens to one.
 *
 * Users can start either or both downloads and click "Continue in background"
 * immediately without waiting for a 1.8 GB file to finish. */
export function SupportModelsStep({
  showEmbedding = true,
  showSummarizer = !isAndroid(),
  onBack,
  onNext,
  onSkip,
}: {
  showEmbedding?: boolean;
  showSummarizer?: boolean;
  onBack?: () => void;
  onNext: () => void;
  onSkip: () => void;
}) {
  const android = isAndroid();
  const [embedding, setEmbedding] = useState(false);
  const [summarizer, setSummarizer] = useState(false);
  const [embeddingBusy, setEmbeddingBusy] = useState(false);
  const [summarizerBusy, setSummarizerBusy] = useState(false);

  const allInstalled = (!showEmbedding || embedding) && (!showSummarizer || summarizer);
  const anyBusy = (showEmbedding && embeddingBusy) || (showSummarizer && summarizerBusy);
  const multiple = showEmbedding && showSummarizer;

  return (
    <div className="wizard-panel">
      <h1>{multiple ? "Kitty's local models" : "Download Kitty's memory model"}</h1>
      <p className="muted">
        {android
          ? "This runs on your phone and handles background memory recall — it doesn't generate chat replies."
          : multiple
            ? 'Optional small models that run privately on this computer — no API cost. You can download them now or later in Settings → Helper models.'
            : 'Long chats get summarized so they stay fast. With this model it happens privately on this computer instead of costing chat tokens.'}
      </p>

      {showEmbedding && (
        <div className="wizard-model-card-group">
          <h2>Memory</h2>
          <p className="muted">
            Lets Kitty remember how you work across conversations with real semantic recall.
          </p>
          <ModelDownloadCard
            role="embedding"
            onInstalledChange={setEmbedding}
            onBusyChange={setEmbeddingBusy}
          />
        </div>
      )}

      {showSummarizer && (
        <div className="wizard-model-card-group">
          <h2>Summarizer (recommended)</h2>
          <p className="muted">
            Folds long chats and writes titles privately on this computer instead of paying your
            chat provider to do it.
          </p>
          <ModelDownloadCard
            role="chat"
            onInstalledChange={setSummarizer}
            onBusyChange={setSummarizerBusy}
          />
        </div>
      )}

      {!allInstalled && (
        <p className="muted">
          {anyBusy
            ? 'Your download will keep running in the background — you can continue right away.'
            : 'Optional — chat works without these, and you can download them anytime in Settings → Helper models.'}
        </p>
      )}

      <div className="wizard-actions">
        {onBack && <button onClick={onBack}>Back</button>}
        {allInstalled ? (
          <button className="primary" onClick={onNext}>
            Continue
          </button>
        ) : anyBusy ? (
          <button className="primary" onClick={onNext}>
            Continue in background
          </button>
        ) : (
          <button onClick={onSkip}>Skip for now</button>
        )}
      </div>
    </div>
  );
}
