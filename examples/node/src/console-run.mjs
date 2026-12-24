/** Stream a submitted run and settle native cleanup before releasing signal handlers. */
export async function streamToConsole(job) {
  const cancel = () => job.abort();
  process.once('SIGINT', cancel);
  process.once('SIGTERM', cancel);
  try {
    for await (const event of job) {
      if (event.type === 'text') process.stdout.write(event.text);
    }
    const result = await job.result;
    process.stdout.write('\n');
    return result;
  } finally {
    // If streaming fails, cancellation must finish native cleanup before this script exits.
    job.abort();
    await job.result;
    process.removeListener('SIGINT', cancel);
    process.removeListener('SIGTERM', cancel);
  }
}
