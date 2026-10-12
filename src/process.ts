import { execFile, execFileSync, spawn, type ChildProcess } from 'node:child_process';
import { RecordFramer, DEFAULT_MAX_RECORD_BYTES } from './record-framer.ts';

const STDERR_TAIL_BYTES = 64 * 1024;
const KILL_GRACE_MS = 3000;
const DRAIN_GRACE_MS = 1000;

export interface ChildOptions {
  bin: string;
  args: string[];
  stdin: string;
  cwd?: string;
  env: Record<string, string>;
  onLine: (line: string) => void;
  /** Maximum UTF-8 record bytes, excluding line delimiters; defaults to 4 MiB. */
  maxRecordBytes?: number;
  /** Called once when the leader process exits, before its output is fully drained. */
  onExit?: () => void;
  /**
   * How long to keep reading after the leader exits. Pipes still open by then are held by a process that left the
   * group, and waiting on it could take forever.
   */
  drainGraceMs?: number;
}

export interface ChildExit {
  exitCode: number | null;
  signal: string | null;
  /** Child stderr tail, including deduplicated [llmb] descendant-inspection diagnostics. */
  stderr: string;
  /** Set when the binary could not be started at all. */
  spawnError?: Error;
  /** A protocol record exceeded the finite byte limit. */
  outputError?: Error;
}

export interface ChildHandle {
  exited: Promise<ChildExit>;
  /**
   * Terminates the leader's group and every process it started that is still alive, including ones that left the
   * group or were reparented when process inspection is available: SIGTERM, then SIGKILL after a grace
   * period or once the leader is gone. Inspection failures are reported in exited.stderr.
   */
  kill(): void;
}

const POLL_MS = 1000;

interface ProcessEntry {
  pid: number;
  ppid: number;
  started: string;
}

/**
 * Remembers every process seen below one leader, by pid and start time. Signalling the leader's group alone misses
 * children that moved to a group of their own (claude's tool shells, codex's MCP servers) and their background jobs,
 * which are reparented to init once their parent exits and can then no longer be traced. The start time keeps a
 * recycled pid from being mistaken for a remembered process.
 */
class DescendantTracker {
  readonly #leader: number;
  readonly #known = new Map<number, string>();
  readonly inspection: ProcessInspection;
  readonly #diagnostic: (message: string) => void;
  #failure: string | undefined;

  constructor(leader: number, inspection: ProcessInspection, diagnostic: (message: string) => void) {
    this.#leader = leader;
    this.inspection = inspection;
    this.#diagnostic = diagnostic;
  }

  failed(error: unknown): void {
    const message = error instanceof Error ? error.message : String(error);
    if (message === this.#failure) return;
    this.#failure = message;
    this.#diagnostic(`[llmb] Descendant tracking degraded: ${message}; process-group termination remains available.`);
  }

  recovered(): void {
    if (this.#failure === undefined) return;
    this.#failure = undefined;
    this.#diagnostic('[llmb] Descendant tracking recovered.');
  }

  snapshot(): ProcessEntry[] {
    try {
      const processes = parseProcesses(this.inspection.sync());
      this.recovered();
      return processes;
    } catch (error) {
      this.failed(error);
      return [];
    }
  }

  observe(processes: ProcessEntry[]): void {
    for (const entry of descendantsOf([this.#leader], processes)) this.#known.set(entry.pid, entry.started);
  }

  /** Live remembered processes and everything currently running below them. */
  survivors(processes: ProcessEntry[]): number[] {
    this.observe(processes);
    const remembered = processes
      .filter((entry) => this.#known.get(entry.pid) === entry.started)
      .map((entry) => entry.pid);
    const pids = new Set([...remembered, ...descendantsOf(remembered, processes).map((entry) => entry.pid)]);
    pids.delete(process.pid);
    for (const pid of pids) if (pid <= 1) pids.delete(pid);
    return [...pids];
  }
}

const trackers = new Map<number, DescendantTracker>();
let poller: NodeJS.Timeout | undefined;
let exitHookInstalled = false;

// Agents fork shells and MCP servers; when this process exits they must not keep running on quota.
function installExitHook(): void {
  if (exitHookInstalled) return;
  exitHookInstalled = true;
  process.once('exit', () => {
    for (const [leader, tracker] of trackers) {
      signalGroup(leader, 'SIGKILL');
      for (const pid of tracker.survivors(tracker.snapshot())) signalPid(pid, 'SIGKILL');
    }
  });
}

function track(
  leader: number,
  inspection: ProcessInspection,
  diagnostic: (message: string) => void,
): DescendantTracker {
  const tracker = new DescendantTracker(leader, inspection, diagnostic);
  trackers.set(leader, tracker);
  if (!poller) {
    poller = setInterval(pollTrackers, POLL_MS);
    poller.unref();
  }
  return tracker;
}

function untrack(leader: number): void {
  trackers.delete(leader);
  if (trackers.size === 0 && poller) {
    clearInterval(poller);
    poller = undefined;
  }
}

/** Internal execution seam; not part of the package root API. */
export interface ProcessInspection {
  async(callback: (error: Error | null, listing: string) => void): void;
  sync(): string;
}

const PS_ARGS = ['-A', '-o', 'pid=,ppid=,lstart='];
// lstart is locale-formatted; a fixed locale keeps two snapshots of the same process comparable.
const PS_OPTIONS = {
  encoding: 'utf8' as const,
  timeout: 5000,
  killSignal: 'SIGKILL' as const,
  env: { ...process.env, LC_ALL: 'C' },
};
const nativeInspection: ProcessInspection = {
  async(callback) {
    execFile('ps', PS_ARGS, PS_OPTIONS, callback);
  },
  sync() {
    return execFileSync('ps', PS_ARGS, PS_OPTIONS);
  },
};
const inspectionsInFlight = new Set<ProcessInspection>();

function pollTrackers(): void {
  const inspectors = new Set([...trackers.values()].map((tracker) => tracker.inspection));
  for (const inspection of inspectors) {
    if (inspectionsInFlight.has(inspection)) continue;
    inspectionsInFlight.add(inspection);
    let completed = false;
    const complete = (error: Error | null, listing: string) => {
      if (completed) return;
      completed = true;
      inspectionsInFlight.delete(inspection);
      const processes = error ? [] : parseProcesses(listing);
      for (const tracker of trackers.values()) {
        if (tracker.inspection !== inspection) continue;
        if (error) tracker.failed(error);
        else {
          tracker.recovered();
          tracker.observe(processes);
        }
      }
    };
    try {
      inspection.async(complete);
    } catch (error) {
      complete(error instanceof Error ? error : new Error(String(error)), '');
    }
  }
}

function parseProcesses(listing: string): ProcessEntry[] {
  const entries: ProcessEntry[] = [];
  for (const line of listing.split('\n')) {
    const match = /^\s*(\d+)\s+(\d+)\s+(.+?)\s*$/.exec(line);
    if (match) entries.push({ pid: Number(match[1]), ppid: Number(match[2]), started: match[3]! });
  }
  return entries;
}

function descendantsOf(roots: number[], processes: ProcessEntry[]): ProcessEntry[] {
  const children = new Map<number, ProcessEntry[]>();
  for (const entry of processes) {
    const siblings = children.get(entry.ppid) ?? [];
    siblings.push(entry);
    children.set(entry.ppid, siblings);
  }
  const found: ProcessEntry[] = [];
  const seen = new Set<number>(roots);
  const queue = [...roots];
  for (let next = queue.shift(); next !== undefined; next = queue.shift()) {
    for (const child of children.get(next) ?? []) {
      if (seen.has(child.pid)) continue;
      seen.add(child.pid);
      found.push(child);
      queue.push(child.pid);
    }
  }
  return found;
}

function signalGroup(pgid: number, signal: NodeJS.Signals): void {
  try {
    process.kill(-pgid, signal);
  } catch {
    // ESRCH: the group is already gone.
  }
}

function signalPid(pid: number, signal: NodeJS.Signals): void {
  try {
    process.kill(pid, signal);
  } catch {
    // ESRCH: already gone.
  }
}

export function startChild(opts: ChildOptions, inspection: ProcessInspection = nativeInspection): ChildHandle {
  installExitHook();
  let child: ChildProcess;
  try {
    // detached puts the child in its own process group so kill() can reach its descendants too.
    child = spawn(opts.bin, opts.args, {
      cwd: opts.cwd,
      env: opts.env,
      detached: true,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
  } catch (error) {
    // Invalid arguments (an empty bin, NUL bytes in argv or env) throw here instead of emitting 'error'.
    return {
      exited: Promise.resolve({ exitCode: null, signal: null, stderr: '', spawnError: error as Error }),
      kill() {},
    };
  }
  const pgid = child.pid;
  let stderr = '';
  let diagnostics = '';
  let outputError: Error | undefined;
  const tracker =
    pgid === undefined
      ? undefined
      : track(pgid, inspection, (message) => {
          diagnostics = (diagnostics + `${message}\n`).slice(-STDERR_TAIL_BYTES / 2);
        });
  let exitInfo: { code: number | null; signal: string | null } | undefined;
  let openStreams = 2;
  let settled = false;
  let killRequested = false;
  let killTimer: NodeJS.Timeout | undefined;
  let drainTimer: NodeJS.Timeout | undefined;
  let resolveExited!: (exit: ChildExit) => void;
  const exited = new Promise<ChildExit>((resolve) => (resolveExited = resolve));

  const settle = (spawnError?: Error) => {
    if (settled) return;
    settled = true;
    clearTimeout(killTimer);
    clearTimeout(drainTimer);
    if (pgid !== undefined) untrack(pgid);
    resolveExited({
      exitCode: exitInfo?.code ?? null,
      signal: exitInfo?.signal ?? null,
      stderr: diagnostics + stderr.slice(-(STDERR_TAIL_BYTES - diagnostics.length)),
      spawnError,
      outputError,
    });
  };
  // 'exit' can fire before the pipes are drained; wait for both pipes too so no trailing line or stderr is lost.
  const maybeSettle = () => {
    if (exitInfo && openStreams === 0) settle();
  };
  const onStreamClosed = () => {
    openStreams--;
    maybeSettle();
  };

  child.on('error', (error) => settle(error));

  child.stderr!.setEncoding('utf8');
  child.stderr!.on('data', (chunk: string) => {
    stderr += chunk;
    if (stderr.length > STDERR_TAIL_BYTES * 2) stderr = stderr.slice(-STDERR_TAIL_BYTES);
  });
  child.stderr!.on('close', onStreamClosed);

  const framer = new RecordFramer(
    opts.maxRecordBytes ?? DEFAULT_MAX_RECORD_BYTES,
    (line) => {
      if (!settled) opts.onLine(line);
    },
    (error) => {
      outputError = error;
      kill();
      child.stdout!.destroy();
    },
  );
  child.stdout!.on('data', (chunk: Buffer) => framer.write(chunk));
  child.stdout!.on('end', () => framer.end());
  child.stdout!.on('close', onStreamClosed);

  child.on('exit', (code, signal) => {
    exitInfo = { code, signal };
    clearTimeout(killTimer);
    // With the leader gone nothing else will reap what it started, and kill() can no longer reach it once settled.
    if (pgid !== undefined) signalGroup(pgid, 'SIGKILL');
    for (const pid of tracker?.survivors(tracker.snapshot()) ?? []) signalPid(pid, 'SIGKILL');
    opts.onExit?.();
    if (openStreams > 0) {
      drainTimer = setTimeout(() => {
        child.stdout!.destroy();
        child.stderr!.destroy();
      }, opts.drainGraceMs ?? DRAIN_GRACE_MS);
    }
    maybeSettle();
  });

  // EPIPE when the child exits before reading its prompt; the exit status reports the real failure.
  child.stdin!.on('error', () => {});
  child.stdin!.end(opts.stdin);

  const kill = () => {
    if (pgid === undefined || settled || exitInfo || killRequested) return;
    killRequested = true;
    // Snapshot before signalling: once the leader dies its children are reparented and no longer traceable.
    const survivors = tracker?.survivors(tracker.snapshot()) ?? [];
    signalGroup(pgid, 'SIGTERM');
    for (const pid of survivors) signalPid(pid, 'SIGTERM');
    killTimer = setTimeout(() => {
      signalGroup(pgid, 'SIGKILL');
      for (const pid of tracker?.survivors(tracker.snapshot()) ?? []) signalPid(pid, 'SIGKILL');
    }, KILL_GRACE_MS);
    killTimer.unref();
  };
  return { exited, kill };
}
