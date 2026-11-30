import { useRef, useState } from 'react';
import { useContextMenu } from '@/components/shared/ContextMenu';
import { fileMenu } from '@/lib/contextMenu';
import { ipc } from '@/lib/ipc';
import { isAndroid } from '@/lib/platform';
import { describeOutput, outputKey } from '@/lib/outputs';
import { listingFor, useArtifactsStore } from '@/stores/artifactsStore';
import { type OutputRef } from '@/stores/chatStore';
import { DocumentIcon } from '@/components/icons/DocumentIcon';
import { FolderIcon } from '@/components/icons/FolderIcon';

/** What a turn left in the chat's `outputs` folder, one quiet card per
    top-level file or folder, between the answer and the message actions.

    Reconciles against the listing of the folder the outputs were made in
    (`outputsCwd`), not whatever cwd the window is on now: once that listing is
    loaded it is the authority — a card whose entry has since been deleted is
    hidden, and size/file-or-folder come from it. The recorded path is kept, so
    changing the working directory mid-chat never re-points a card at a
    different folder's same-named file. With no listing for that folder (e.g.
    the cwd changed), the recorded refs are shown as-is. */
export function OutputCards({
  outputs,
  outputsCwd,
}: {
  outputs: OutputRef[];
  outputsCwd?: string;
}) {
  const entries = useArtifactsStore((s) => listingFor(s, outputsCwd ?? null));
  const byName = entries ? new Map(entries.map((e) => [outputKey(e.name), e])) : null;

  const cards: OutputRef[] = [];
  for (const o of outputs) {
    if (!byName) {
      cards.push(o);
      continue;
    }
    const live = byName.get(outputKey(o.name));
    if (live) cards.push({ ...o, isDir: live.is_dir, size: live.size });
  }
  if (cards.length === 0) return null;

  return (
    <div className="output-cards">
      {cards.map((o) => (
        <OutputCard key={outputKey(o.name)} output={o} />
      ))}
    </div>
  );
}

function OutputCard({ output }: { output: OutputRef }) {
  const [error, setError] = useState<string | null>(null);
  const hasPane = useArtifactsStore((s) => s.hasPane);
  const setOpen = useArtifactsStore((s) => s.setOpen);
  const android = isAndroid();

  const act = async (p: Promise<unknown>, what: string) => {
    try {
      await p;
      setError(null);
    } catch (e) {
      setError(`Couldn't ${what}: ${String(e)}`);
    }
  };
  const cardRef = useRef<HTMLDivElement>(null);
  useContextMenu(cardRef, () =>
    android
      ? null
      : fileMenu({
          open: () => void act(ipc.openPath(output.path), 'open it'),
          reveal: () => void act(ipc.revealPath(output.path), 'show it'),
          copyPath: () => void act(navigator.clipboard.writeText(output.path), 'copy its path'),
        })
  );

  return (
    <div className="output-card" ref={cardRef}>
      <div className="output-card-main">
        <span className="output-card-icon" aria-hidden="true">
          {output.isDir ? <FolderIcon /> : <DocumentIcon />}
        </span>
        <div className="output-card-text">
          {android ? (
            // Nothing on a phone can open a file inside the app's private
            // storage; Download is the way out, so the name is just a label.
            <span className="output-card-name" title={output.name}>
              {output.name}
            </span>
          ) : (
            <button
              type="button"
              className="output-card-name"
              title={`Open ${output.path}`}
              onClick={() => void act(ipc.openPath(output.path), 'open it')}
            >
              {output.name}
            </button>
          )}
          <span className="output-card-desc muted">{describeOutput(output)}</span>
        </div>
      </div>
      <div className="output-card-actions">
        {android ? (
          output.isDir ? (
            <>
              <button type="button" className="link" onClick={() => setOpen(true)}>
                Browse
              </button>
              <button
                type="button"
                className="link"
                onClick={() => void act(ipc.downloadDirectoryZip(output.path), 'download ZIP')}
              >
                Download ZIP
              </button>
            </>
          ) : (
            <>
              <button
                type="button"
                className="link"
                onClick={() => void act(ipc.openPath(output.path), 'open it')}
              >
                Open
              </button>
              <button
                type="button"
                className="link"
                onClick={() => void act(ipc.shareFile(output.path), 'share it')}
              >
                Share
              </button>
              <button
                type="button"
                className="link"
                onClick={() => void act(ipc.downloadFile(output.path), 'download it')}
              >
                Download
              </button>
            </>
          )
        ) : hasPane ? (
          <button type="button" className="link" onClick={() => setOpen(true)}>
            Show in artifacts
          </button>
        ) : (
          <button
            type="button"
            className="link"
            onClick={() => void act(ipc.revealPath(output.path), 'show it')}
          >
            Show in folder
          </button>
        )}
      </div>
      {error && (
        <p className="output-card-error muted" role="alert">
          {error}
        </p>
      )}
    </div>
  );
}
