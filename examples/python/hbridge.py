import json
import os
import subprocess
from contextlib import contextmanager

HBRIDGE = os.environ.get("HBRIDGE_BIN", "hbridge")


class Agent:
    """A running agent. `events` ends with `done`; `stop` may be called from any thread."""

    def __init__(self, process):
        self._process = process

    def events(self):
        for line in self._process.stdout:
            yield json.loads(line)

    def stop(self):
        # SIGTERM lets hbridge stop the agent and remove its container. SIGKILL would not.
        self._process.terminate()


@contextmanager
def run_agent(spec):
    """Starts an agent, and leaves none behind when the block ends."""
    process = subprocess.Popen(
        [HBRIDGE, "run", "-f", "jsonl", "--spec", "-"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8",
    )
    try:
        try:
            with process.stdin:
                json.dump(spec, process.stdin)
        except BrokenPipeError:
            pass  # hbridge stopped reading; its exit says why.
        yield Agent(process)
    finally:
        process.terminate()  # Does nothing after hbridge exited.
        process.stdout.close()
        process.wait()
