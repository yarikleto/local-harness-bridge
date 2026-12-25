#!/usr/bin/env python3
"""Deterministic provider fixture for native tests; never calls a model service."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

ENV = os.environ
ARGS = sys.argv[1:]
HARNESS = ENV.get("FAKE_HARNESS", "claude")
MODE = ENV.get("FAKE_MODE", "ok")
SESSION = "00000000-0000-4000-8000-000000000001"


def emit(record, ending="\n"):
    line = json.dumps(record, ensure_ascii=False, separators=(",", ":")) + ending
    sys.stdout.write(line)
    sys.stdout.flush()
    return len(line.encode("utf-8"))


def init(api_source="none"):
    if HARNESS == "codex":
        emit({"type": "thread.started", "thread_id": SESSION})
        emit({"type": "turn.started"})
    else:
        emit({"type": "system", "subtype": "init", "session_id": SESSION,
              "model": "fake-model", "apiKeySource": api_source})


def answer(value, ending="\n"):
    if HARNESS == "codex":
        emit({"type": "item.completed", "item": {"id": "answer", "type": "agent_message", "text": value}})
        emit({"type": "turn.completed", "usage": {"input_tokens": 1, "output_tokens": 1}}, ending)
    else:
        emit({"type": "assistant", "session_id": SESSION,
              "message": {"content": [{"type": "text", "text": value}]}})
        emit({"type": "result", "subtype": "success", "is_error": False,
              "session_id": SESSION, "result": value,
              "usage": {"input_tokens": 1, "output_tokens": 1}}, ending)


def write_marker(name, value):
    if ENV.get(name):
        Path(ENV[name]).write_text(json.dumps(value), encoding="utf-8")


# Both normal provider login probes are handled before run behavior.
if ARGS[:2] == ["auth", "status"]:
    logged = ENV.get("FAKE_LOGGED_IN", "1") != "0"
    method = ENV.get("FAKE_AUTH_METHOD", "claude.ai") if logged else "none"
    if method == "oauth_token" and "CLAUDE_CODE_OAUTH_TOKEN" not in ENV and ENV.get("FAKE_TOKEN_IN_SETTINGS") != "1":
        method = "claude.ai"
    emit({"loggedIn": logged, "authMethod": method, "apiProvider": "firstParty"})
    sys.exit(0 if logged else 1)
if ARGS[:2] == ["login", "status"]:
    status = ENV.get("FAKE_LOGIN_STATUS", "Logged in using ChatGPT")
    sys.stderr.write(status + "\n")
    sys.exit(0 if status.startswith("Logged in") else 1)
if "--version" in ARGS:
    print("fixture 1.0.0")
    sys.exit(0)
if "--help" in ARGS:
    print("--print --output-format --input-format --verbose --permission-mode --permission-prompts "
          "--tools --disallowedTools --strict-mcp-config --setting-sources --model --effort --add-dir "
          "--append-system-prompt --resume --no-session-persistence --json-schema --json "
          "--skip-git-repo-check --sandbox --cd --ephemeral --output-schema --config "
          "--dangerously-bypass-approvals-and-sandbox --ignore-user-config --ignore-rules")
    sys.exit(0)

prompt = sys.stdin.read()
write_marker("FAKE_DUMP", {"argv": ARGS, "stdin": prompt, "cwd": os.getcwd(), "env": dict(ENV)})

if MODE == "fail":
    sys.stderr.write(ENV.get("FAKE_STDERR", "fixture failed") + "\n")
    sys.exit(int(ENV.get("FAKE_EXIT", "1")))
if MODE == "api-key":
    init("ANTHROPIC_API_KEY")
    while True:
        time.sleep(1)
if MODE == "oversized":
    init()
    sys.stdout.write("🧩" * int(ENV.get("FAKE_RECORD_CHARS", "1024")))
    sys.stdout.flush()
    while True:
        time.sleep(1)
if MODE == "utf8-split":
    # Write individual bytes, including inside a Unicode character and CRLF delimiter.
    raw = json.dumps({"type": "assistant", "message": {"content": [{"type": "text", "text": "🧩 Привет"}]}}, ensure_ascii=False)
    for byte in (raw + "\r\n").encode("utf-8"):
        os.write(sys.stdout.fileno(), bytes([byte]))
    emit({"type": "result", "subtype": "success", "is_error": False, "result": "🧩 Привет"}, "")
    sys.exit(0)

init()
if MODE == "volume":
    payload = "🧩" * int(ENV.get("FAKE_PAYLOAD_CHARS", "256"))
    written = 0
    count = int(ENV.get("FAKE_RECORDS", "11000"))
    for index in range(count):
        written += emit({"type": "fake_progress", "index": index, "payload": payload})
        if ENV.get("FAKE_BATCH_DELAY_MS") and index % 32 == 0:
            time.sleep(float(ENV["FAKE_BATCH_DELAY_MS"]) / 1000)
    write_marker("FAKE_VOLUME_MARKER", {"records": count, "bytes": written})
    answer("volume complete")
elif MODE in ("hang", "linger"):
    stubborn = ENV.get("FAKE_STUBBORN") == "1"
    code = "import signal,time; " + ("signal.signal(signal.SIGTERM, signal.SIG_IGN); " if stubborn else "") + "time.sleep(1000)"
    child = subprocess.Popen([sys.executable, "-c", code],
                             stdin=subprocess.DEVNULL,
                             stdout=sys.stdout if MODE == "linger" else subprocess.DEVNULL,
                             stderr=sys.stderr if MODE == "linger" else subprocess.DEVNULL,
                             start_new_session=ENV.get("FAKE_OWN_GROUP") == "1")
    pids = {"leader": os.getpid(), "grandchild": child.pid, "tmpdir": ENV.get("TMPDIR")}
    write_marker("FAKE_PIDS", pids)
    emit({"type": "fake_pids", **pids})
    if stubborn:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    if MODE == "linger":
        time.sleep(float(ENV.get("FAKE_DELAY_MS", "2200")) / 1000)
        answer("OK")
    else:
        while True:
            time.sleep(1)
elif MODE == "no-terminal":
    if HARNESS == "codex":
        emit({"type": "item.completed", "item": {"id": "partial", "type": "agent_message", "text": "partial"}})
    else:
        emit({"type": "assistant", "message": {"content": [{"type": "text", "text": "partial"}]}})
elif MODE == "malformed-terminal":
    emit({"type": "turn.failed", "error": {"message": 1}} if HARNESS == "codex"
         else {"type": "result", "subtype": "success", "is_error": "false"})
elif MODE == "unknown":
    sys.stdout.write("provider diagnostic without JSON\n")
    sys.stdout.flush()
    emit({"type": "future_extension", "field": "preserved"})
    answer("OK")
elif MODE == "write":
    try:
        Path(ENV["FAKE_WRITE_PATH"]).write_text("changed", encoding="utf-8")
        answer("write allowed")
    except OSError:
        answer("write denied")
elif MODE == "shell":
    # The prompt is a script acting as a hostile or ordinary agent inside the sandbox.
    done = subprocess.run(["sh", "-c", prompt], stdin=subprocess.DEVNULL, capture_output=True, text=True)
    answer(done.stdout + done.stderr)
else:
    answer(prompt if MODE == "echo" else ENV.get("FAKE_TEXT", "OK"))
