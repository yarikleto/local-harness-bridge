import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import express from 'express';
import { createClient, isSuccessfulResult } from 'harness-bridge';

// Bound subscription load and waiting requests independently.
const CONCURRENCY = 2;
const MAX_QUEUED_RUNS = 8;
const MAX_PROMPT_CHARACTERS = 12_000;
const REQUEST_BODY_LIMIT = '16kb';
// Provider execution budget in milliseconds; native cancellation still owns cleanup.
const RUN_TIMEOUT_MS = 120_000;

/** The application's own configuration chooses the workspace, harness, and permission. */
export function createExampleApp({ bridge = createClient(), cwd = process.cwd(), signal } = {}) {
  const app = express();
  const pool = bridge.createPool({ concurrency: CONCURRENCY });
  const workspace = resolve(cwd);
  app.use(express.json({ limit: REQUEST_BODY_LIMIT }));

  app.post('/run', async (req, res) => {
    if (signal?.aborted) {
      res.status(503).json({ error: 'The server is shutting down.' });
      return;
    }
    const prompt = req.body?.prompt;
    if (typeof prompt !== 'string' || prompt.trim().length === 0 || prompt.length > MAX_PROMPT_CHARACTERS) {
      res.status(400).json({ error: `Provide a non-empty prompt of at most ${MAX_PROMPT_CHARACTERS} characters.` });
      return;
    }
    if (pool.queued >= MAX_QUEUED_RUNS) {
      res.status(429).json({ error: 'The agent queue is full. Try again later.' });
      return;
    }

    const cancellation = new AbortController();
    const disconnect = () => {
      if (!res.writableEnded) cancellation.abort();
    };
    res.once('close', disconnect);
    try {
      const job = pool.run({
        harness: 'claude',
        prompt,
        cwd: workspace,
        permission: 'read-only',
        timeoutMs: RUN_TIMEOUT_MS,
        signal: signal ? AbortSignal.any([signal, cancellation.signal]) : cancellation.signal,
      });
      // Consume streaming events as they arrive so a long result cannot fill the replay buffer.
      for await (const _event of job) {
        /* This route returns the final response. */
      }
      const result = await job.result;
      if (!res.destroyed) res.status(isSuccessfulResult(result) ? 200 : 502).json(result);
    } finally {
      res.removeListener('close', disconnect);
    }
  });

  app.use((error, _req, res, _next) => {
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
  });
  return app;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const shutdown = new AbortController();
  const app = createExampleApp({ cwd: process.env.EXAMPLE_WORKSPACE ?? process.cwd(), signal: shutdown.signal });
  const server = app.listen(3000, '127.0.0.1', () => {
    console.log('harness-bridge example: http://127.0.0.1:3000');
  });
  const stop = () => {
    shutdown.abort();
    server.close();
  };
  process.once('SIGINT', stop);
  process.once('SIGTERM', stop);
  server.once('close', () => {
    process.removeListener('SIGINT', stop);
    process.removeListener('SIGTERM', stop);
  });
}
