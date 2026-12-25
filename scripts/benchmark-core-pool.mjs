import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';
import { createClient } from 'local-harness-bridge';

// Control calls exercise real native startup and IPC without provider credentials or model quota.
const mode = process.argv[2] ?? 'pooled';
const requests = Number(process.argv[3] ?? 500);
if (!['pooled', 'isolated'].includes(mode) || !Number.isSafeInteger(requests) || requests <= 0) {
  throw new Error('Usage: node scripts/benchmark-core-pool.mjs [pooled|isolated] [positive request count]');
}
const client = createClient({
  bin: process.env.HBRIDGE_BIN ?? fileURLToPath(new URL('../core/target/release/hbridge', import.meta.url)),
  ...(mode === 'pooled' && { corePool: { concurrency: 1 } }),
});
const latencies = [];
const started = performance.now();
try {
  for (let index = 0; index < requests; index++) {
    const submitted = performance.now();
    const info = await client.request('protocol.info');
    if (info.version !== 1) throw new Error('Unexpected protocol version');
    latencies.push(performance.now() - submitted);
  }
} finally {
  await client.close();
}
latencies.sort((left, right) => left - right);
console.log(
  JSON.stringify({
    mode,
    requests,
    elapsedMs: performance.now() - started,
    p50Ms: latencies[Math.ceil(requests * 0.5) - 1],
    p95Ms: latencies[Math.ceil(requests * 0.95) - 1],
  }),
);
