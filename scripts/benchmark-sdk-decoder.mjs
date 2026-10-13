import { performance } from 'node:perf_hooks';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

// Deliberately fragmented large frames expose prefix-copying costs without providers or model quota.
const PAYLOAD_BYTES = 4 * 1024 * 1024;
const CHUNK_BYTES = 1024;
const FRAME_COUNT = 3;
const source = process.argv[2]
  ? pathToFileURL(resolve(process.argv[2]))
  : new URL('../packages/node/dist/rpc-decoder.js', import.meta.url);
const { RpcDecoder } = await import(source);
const frame = Buffer.from(`${JSON.stringify({ version: 1, id: '1', result: 'x'.repeat(PAYLOAD_BYTES) })}\n`);
let messages = 0;
const decoder = new RpcDecoder({
  maxResponseBytes: frame.length,
  onMessage: () => messages++,
  onFailure: (error) => {
    throw new Error(error);
  },
});
const cpuStart = process.cpuUsage();
const started = performance.now();
for (let repeat = 0; repeat < FRAME_COUNT; repeat++) {
  for (let offset = 0; offset < frame.length; offset += CHUNK_BYTES) {
    decoder.write(frame.subarray(offset, offset + CHUNK_BYTES));
  }
}
decoder.end();
if (messages !== FRAME_COUNT) throw new Error('Missing response frames');
const cpu = process.cpuUsage(cpuStart);
console.log(
  JSON.stringify({
    frames: FRAME_COUNT,
    payloadMiB: PAYLOAD_BYTES / (1024 * 1024),
    chunkBytes: CHUNK_BYTES,
    elapsedMs: performance.now() - started,
    cpuMs: (cpu.user + cpu.system) / 1000,
    processPeakRssMiB: process.resourceUsage().maxRSS / 1024,
  }),
);
