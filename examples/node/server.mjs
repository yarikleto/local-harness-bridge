import { once } from 'node:events';
import { createServer } from 'node:http';
import { json } from 'node:stream/consumers';
import { runAgent } from './hbridge.mjs';

const PORT = Number(process.env.PORT ?? 3000);
const WORKSPACE = process.env.AGENT_WORKSPACE; // The directory that the agent can read.
const MAX_RUNNING = 2; // Each agent may use up to 4 GB of memory.
const MAX_BODY_BYTES = 64 * 1024;
const TIMEOUT_MS = 5 * 60_000;

if (!WORKSPACE) throw new Error('Set AGENT_WORKSPACE to the directory that the agent can read.');

const shutdown = new AbortController();
let running = 0;

/** The app chooses everything except the prompt and the conversation to continue. */
const specFor = ({ prompt, session }) => ({
  harness: 'claude',
  prompt,
  ...(session && { resume: session }),
  cwd: WORKSPACE,
  permission: 'read-only',
  sandbox: { kind: 'docker', home: 'example-app' },
  timeoutMs: TIMEOUT_MS,
  label: 'example-app',
});

/** Returns the status and message for a request that must not start an agent. */
function refusal(req) {
  // Other websites in your browser can reach local ports, so accept only what this app's own pages send.
  if (![`127.0.0.1:${PORT}`, `localhost:${PORT}`].includes(req.headers.host)) return [403, 'Unknown host.'];
  if (req.method !== 'POST' || req.url !== '/ask') return [404, 'Use POST /ask.'];
  if (!req.headers['content-type']?.startsWith('application/json')) return [415, 'Send JSON.'];
  if (!(Number(req.headers['content-length']) <= MAX_BODY_BYTES)) return [413, 'The request is too large.'];
  if (shutdown.signal.aborted) return [503, 'The app is closing.'];
  if (running >= MAX_RUNNING) return [429, 'Other agents are still working. Try again later.'];
}

/** Sends `text` lines while the agent writes, then one `done` or `error` line. */
async function streamAnswer(spec, res) {
  const disconnected = new AbortController();
  res.once('close', () => disconnected.abort());
  const signal = AbortSignal.any([disconnected.signal, shutdown.signal]);
  const send = async (message) => {
    if (!res.write(`${JSON.stringify(message)}\n`)) await once(res, 'drain', { signal });
  };

  res.writeHead(200, { 'Content-Type': 'application/x-ndjson' });
  let result;
  for await (const event of runAgent(spec, signal)) {
    if (event.type === 'text') await send({ type: 'text', text: event.text });
    if (event.type === 'done') result = event.result; // Only this event decides whether the run succeeded.
  }
  if (result?.ok) return send({ type: 'done', session: result.sessionId });
  console.error('Agent run failed:', result?.error ?? result?.cleanupIssues ?? 'no result');
  return send({ type: 'error', kind: result?.error?.kind ?? 'agent' });
}

const server = createServer(async (req, res) => {
  const reject = (status, error) => {
    res.writeHead(status, { 'Content-Type': 'application/json', Connection: 'close' });
    res.end(JSON.stringify({ error }));
  };
  const refused = refusal(req);
  if (refused) return reject(...refused);

  running += 1;
  try {
    const { prompt, session } = (await json(req).catch(() => null)) ?? {};
    if (typeof prompt !== 'string' || !prompt.trim() || !['undefined', 'string'].includes(typeof session))
      return reject(400, 'Send a non-empty "prompt", and optionally a "session".');
    await streamAnswer(specFor({ prompt, session }), res);
  } catch (error) {
    if (!res.destroyed) console.error('Request failed:', error);
  } finally {
    running -= 1;
    res.end();
  }
});

// Stop the agents and wait until their containers are gone.
for (const name of ['SIGINT', 'SIGTERM'])
  process.on(name, () => {
    shutdown.abort();
    server.close();
  });

server.listen(PORT, '127.0.0.1', () => console.log(`Listening on http://127.0.0.1:${PORT}`));
