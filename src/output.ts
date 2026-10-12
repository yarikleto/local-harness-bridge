import type { Writable } from 'node:stream';

/** Internal streaming write: one record at a time; cancellation also releases a stalled drain. */
export function writeOutput(output: Writable, text: string, signal?: AbortSignal): Promise<boolean> {
  if (output.destroyed || !output.writable) return Promise.resolve(false);
  return new Promise((resolve) => {
    const complete = (ok: boolean) => {
      output.off('drain', onDrain);
      output.off('error', onFailure);
      output.off('close', onFailure);
      output.off('finish', onFailure);
      signal?.removeEventListener('abort', onFailure);
      resolve(ok);
    };
    const onDrain = () => complete(true);
    const onFailure = () => complete(false);
    output.once('drain', onDrain);
    output.once('error', onFailure);
    output.once('close', onFailure);
    output.once('finish', onFailure);
    signal?.addEventListener('abort', onFailure, { once: true });
    try {
      if (output.write(text)) complete(true);
      else if (signal?.aborted) complete(false);
    } catch {
      complete(false);
    }
  });
}
