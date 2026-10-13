/** Keep request cancellation attached until the submitted run has completed. */
export async function runForResponse({ pool, response, shutdownSignal, spec }) {
  const cancellation = new AbortController();
  const disconnect = () => {
    if (!response.writableEnded) cancellation.abort();
  };
  response.once('close', disconnect);
  try {
    return await pool.runToCompletion({
      ...spec,
      signal: shutdownSignal ? AbortSignal.any([shutdownSignal, cancellation.signal]) : cancellation.signal,
    });
  } finally {
    response.removeListener('close', disconnect);
  }
}

export function respondToError(error, _req, res, _next) {
  if (res.destroyed) return;
  if (error.type === 'entity.too.large') {
    res.status(413).json({ error: 'Request body is too large.' });
    return;
  }
  // The JSON parser also rejects unsupported encodings and charsets.
  if (typeof error.type === 'string' && error.status >= 400 && error.status < 500) {
    res.status(error.status).json({ error: 'Invalid request body.' });
    return;
  }
  console.error('Agent request failed:', error);
  res.status(500).json({ error: 'Internal server error.' });
}
