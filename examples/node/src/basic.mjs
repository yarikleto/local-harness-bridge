import { isSuccessfulResult, run } from 'local-harness-bridge';
import { streamToConsole } from './console-run.mjs';

const job = run({
  harness: 'claude',
  prompt: process.argv.slice(2).join(' ') || 'Explain the public API of this repository in a few sentences.',
  cwd: process.cwd(),
  permission: 'read-only',
});

const result = await streamToConsole(job);
if (!isSuccessfulResult(result)) {
  console.error(result.error ?? result.cleanupIssues);
  process.exitCode = 1;
}
