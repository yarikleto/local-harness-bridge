import json
import os
import select
import signal
import socket
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from hbridge import run_agent

PORT = int(os.environ.get("PORT", "3000"))
WORKSPACE = os.environ.get("AGENT_WORKSPACE")  # The directory that the agent can read.
MAX_RUNNING = 2  # Each agent may use up to 4 GB of memory.
MAX_BODY_BYTES = 64 * 1024
TIMEOUT_MS = 5 * 60_000

slots = threading.BoundedSemaphore(MAX_RUNNING)
closing = threading.Event()


def spec_for(prompt, session):
    """The app chooses everything except the prompt and the conversation to continue."""
    spec = {
        "harness": "claude",
        "prompt": prompt,
        "cwd": WORKSPACE,
        "permission": "read-only",
        "sandbox": {"kind": "docker", "home": "example-app"},
        "timeoutMs": TIMEOUT_MS,
        "label": "example-app",
    }
    return {**spec, "resume": session} if session else spec


def stop_when_abandoned(agent, connection, finished):
    """Stops the agent when the client disconnects or the app closes."""
    while not finished.wait(0.25):
        readable, _, _ = select.select([connection], [], [], 0)
        try:
            disconnected = readable and not connection.recv(1, socket.MSG_PEEK)
        except OSError:
            disconnected = True
        if disconnected or closing.is_set():
            return agent.stop()


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        refused = self.refusal()
        if refused:
            return self.reject(*refused)
        if not slots.acquire(blocking=False):
            return self.reject(429, "Other agents are still working. Try again later.")
        try:
            request = self.read_request()
            if request is None:
                return self.reject(400, 'Send a non-empty "prompt", and optionally a "session".')
            self.stream_answer(spec_for(*request))
        except ConnectionError:
            pass  # The client disconnected.
        finally:
            slots.release()

    def refusal(self):
        """Returns the status and message for a request that must not start an agent."""
        # Other websites in your browser can reach local ports, so accept only what this app's own pages send.
        if self.headers.get("Host") not in (f"127.0.0.1:{PORT}", f"localhost:{PORT}"):
            return 403, "Unknown host."
        if self.path != "/ask":
            return 404, "Use POST /ask."
        if not self.headers.get("Content-Type", "").startswith("application/json"):
            return 415, "Send JSON."
        length = self.headers.get("Content-Length", "")
        if not length.isdecimal() or int(length) > MAX_BODY_BYTES:
            return 413, "The request is too large."
        if closing.is_set():
            return 503, "The app is closing."
        return None

    def read_request(self):
        try:
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        except ValueError:
            return None
        if not isinstance(body, dict):
            return None
        prompt, session = body.get("prompt"), body.get("session")
        valid = isinstance(prompt, str) and prompt.strip() and isinstance(session, (str, type(None)))
        return (prompt, session) if valid else None

    def stream_answer(self, spec):
        """Sends `text` lines while the agent writes, then one `done` or `error` line."""
        self.send_response(200)
        self.send_header("Content-Type", "application/x-ndjson")
        self.end_headers()
        result = {}
        finished = threading.Event()
        try:
            with run_agent(spec) as agent:
                threading.Thread(target=stop_when_abandoned, args=(agent, self.connection, finished)).start()
                for event in agent.events():
                    if event["type"] == "text":
                        self.send_line({"type": "text", "text": event["text"]})
                    if event["type"] == "done":  # Only this event decides whether the run succeeded.
                        result = event["result"]
        except FileNotFoundError as problem:
            print("Cannot start hbridge:", problem, file=sys.stderr)
        finally:
            finished.set()
        if result.get("ok"):
            return self.send_line({"type": "done", "session": result.get("sessionId")})
        problem = result.get("error") or {}
        print("Agent run failed:", problem or result.get("cleanupIssues", "no result"), file=sys.stderr)
        self.send_line({"type": "error", "kind": problem.get("kind", "agent")})

    def send_line(self, message):
        self.wfile.write(json.dumps(message).encode() + b"\n")
        self.wfile.flush()

    def reject(self, status, error):
        body = json.dumps({"error": error}).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


class Server(ThreadingHTTPServer):
    daemon_threads = False  # Closing the server waits for its requests, and so for their agents.


def main():
    if not WORKSPACE:
        sys.exit("Set AGENT_WORKSPACE to the directory that the agent can read.")
    server = Server(("127.0.0.1", PORT), Handler)

    def close(*_):
        closing.set()
        threading.Thread(target=server.shutdown).start()  # It waits for serve_forever, which this thread runs.

    for name in (signal.SIGINT, signal.SIGTERM):
        signal.signal(name, close)
    print(f"Listening on http://127.0.0.1:{PORT}", flush=True)
    server.serve_forever()
    server.server_close()


if __name__ == "__main__":
    main()
