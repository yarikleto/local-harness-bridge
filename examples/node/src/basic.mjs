import { isSuccessfulResult, run } from 'harness-bridge';

const job = run({
  harness: 'claude',
  prompt: process.argv.slice(2).join(' ') || 'Explain the public API of this repository in a few sentences.',
  cwd: process.cwd(),
  permission: 'read-only',
});

process.once('SIGINT', () => job.abort());
for await (const event of job) {
  if (event.type === 'text') process.stdout.write(event.text);
}
const result = await job.result;
process.stdout.write('\n');
if (!isSuccessfulResult(result)) {
  console.error(result.error ?? result.cleanupIssues);
  process.exitCode = 1;
}
