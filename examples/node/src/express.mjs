import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import express from 'express';
import { createClient, isSuccessfulResult } from 'local-harness-bridge';
import { runForResponse, respondToError } from './http-run.mjs';
import { serveUntilShutdown } from './server.mjs';

// Bound subscription load and waiting requests independently.
const CONCURRENCY = 2;
const MAX_QUEUED_RUNS = 8;
const MAX_PROMPT_CHARACTERS = 12_000;
const REQUEST_BODY_LIMIT = '16kb';
// Provider execution budget in milliseconds; native cancellation still owns cleanup.
const RUN_TIMEOUT_MS = 120_000;

/** The application's own configuration chooses the workspace, harness, and permission. */
export function createExampleApp({ bridge, cwd = process.cwd(), signal } = {}) {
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

    const result = await runForResponse({
      pool,
      response: res,
      shutdownSignal: signal,
      spec: {
        harness: 'claude',
        prompt,
        cwd: workspace,
        permission: 'read-only',
        timeoutMs: RUN_TIMEOUT_MS,
      },
    });
    if (!res.destroyed) res.status(isSuccessfulResult(result) ? 200 : 502).json(result);
  });

  app.use(respondToError);
  return app;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const shutdown = new AbortController();
  const bridge = createClient({ corePool: { concurrency: CONCURRENCY, maxQueued: MAX_QUEUED_RUNS } });
  const app = createExampleApp({
    bridge,
    cwd: process.env.EXAMPLE_WORKSPACE ?? process.cwd(),
    signal: shutdown.signal,
  });
  serveUntilShutdown(app, { shutdown, close: () => bridge.close() });
}
