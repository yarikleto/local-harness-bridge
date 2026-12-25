/** Cancel active requests and stop accepting connections on process shutdown. */
export function serveUntilShutdown(app, { shutdown, close }) {
  const server = app.listen(3000, '127.0.0.1', () => {
    console.log('local-harness-bridge example: http://127.0.0.1:3000');
  });
  const stop = () => {
    if (shutdown.signal.aborted) return;
    shutdown.abort();
    server.close();
    close().catch((error) => {
      console.error('Native bridge shutdown failed:', error);
      process.exitCode = 1;
    });
  };
  process.once('SIGINT', stop);
  process.once('SIGTERM', stop);
  server.once('close', () => {
    process.removeListener('SIGINT', stop);
    process.removeListener('SIGTERM', stop);
  });
}
