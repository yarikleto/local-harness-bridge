import { isSuccessfulResult, run } from 'harness-bridge';

const job = run({
  harness: 'claude',
  prompt: process.argv.slice(2).join(' ') || 'Explain the public API of this repository in a few sentences.',
  cwd: process.cwd(),
  permission: 'read-only',
});

const cancel = () => job.abort();
process.once('SIGINT', cancel);
process.once('SIGTERM', cancel);
try {
  for await (const event of job) {
    if (event.type === 'text') process.stdout.write(event.text);
  }
  const result = await job.result;
  process.stdout.write('\n');
  if (!isSuccessfulResult(result)) {
    console.error(result.error ?? result.cleanupIssues);
    process.exitCode = 1;
  }
} finally {
  // If streaming fails, cancellation must finish native cleanup before this script exits.
  job.abort();
  await job.result;
  process.removeListener('SIGINT', cancel);
  process.removeListener('SIGTERM', cancel);
}
