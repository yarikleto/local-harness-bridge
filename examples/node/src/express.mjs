import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import express from 'express';
import { createClient, isSuccessfulResult } from 'harness-bridge';

/** The application's own configuration chooses the workspace, harness, and permission. */
export function createExampleApp({ bridge = createClient(), cwd = process.cwd() } = {}) {
  const app = express();
  const pool = bridge.createPool({ concurrency: 2, perHarness: { claude: 2 } });
  const workspace = resolve(cwd);
  app.use(express.json({ limit: '16kb' }));

  app.post('/run', async (req, res) => {
    const prompt = req.body?.prompt;
    if (typeof prompt !== 'string' || prompt.trim().length === 0 || prompt.length > 12_000) {
      res.status(400).json({ error: 'Provide a non-empty prompt of at most 12000 characters.' });
      return;
    }
    if (pool.queued >= 8) {
      res.status(429).json({ error: 'The agent queue is full. Try again later.' });
      return;
    }

    const cancellation = new AbortController();
    const disconnect = () => {
      if (!res.writableEnded) cancellation.abort();
    };
    res.once('close', disconnect);
    const job = pool.run({
      harness: 'claude',
      prompt,
      cwd: workspace,
      permission: 'read-only',
      timeoutMs: 120_000,
      signal: cancellation.signal,
      // Docker is the default; build the core's agent image and authenticate before using this example.
    });
    try {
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
    res.status(error.status === 413 ? 413 : 400).json({ error: 'Invalid request body.' });
  });
  return app;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const app = createExampleApp({ cwd: process.env.EXAMPLE_WORKSPACE ?? process.cwd() });
  const server = app.listen(3000, '127.0.0.1', () => {
    console.log('harness-bridge example: http://127.0.0.1:3000');
  });
  process.once('SIGINT', () => server.close());
}
