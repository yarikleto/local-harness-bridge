import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';

const HBRIDGE = process.env.HBRIDGE_BIN ?? 'hbridge';

/** Runs an agent and yields its events, the last of which is `done`. Aborting `signal` stops the agent. */
export async function* runAgent(spec, signal) {
  const hbridge = spawn(HBRIDGE, ['run', '-f', 'jsonl', '--spec', '-'], { stdio: ['pipe', 'pipe', 'inherit'] });
  const exited = new Promise((resolve) => {
    hbridge.once('close', () => resolve());
    hbridge.once('error', (error) => resolve(error));
  });
  // SIGTERM lets hbridge stop the agent and remove its container. SIGKILL would not.
  const stop = () => hbridge.kill('SIGTERM');
  signal.addEventListener('abort', stop);
  if (signal.aborted) stop();
  hbridge.stdin.on('error', () => {}); // If hbridge stops reading, its exit says why.
  hbridge.stdin.end(JSON.stringify(spec));
  try {
    for await (const line of createInterface({ input: hbridge.stdout })) yield JSON.parse(line);
    const problem = await exited;
    if (problem) throw problem;
  } finally {
    stop(); // The caller may have stopped reading early. This does nothing after hbridge exited.
    await exited;
    signal.removeEventListener('abort', stop);
  }
}
