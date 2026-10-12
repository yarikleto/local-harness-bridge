import { resolve } from 'node:path';
import { EFFORTS, HARNESSES, PERMISSIONS, type RunSpec, type ResolvedSpec, type RunError } from './types.ts';

// setTimeout fires after 1 ms for anything longer, which would turn a generous timeout into an instant one.
const MAX_TIMEOUT_MS = 2 ** 31 - 1;
// Linux (and so every container) caps a single argument at 128 KiB, and macOS all of argv plus env at about 1 MB;
// past either, exec fails with E2BIG far from the cause. systemPrompt and claude's schema each travel as one argument.
const MAX_ARGUMENT_BYTES = 100 * 1024;
// Both harnesses hand out UUID session ids. codex treats anything else as a thread *name* and silently starts afresh.
const SESSION_ID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export const PROFILE_KEYS = [
  'description',
  'harness',
  'model',
  'effort',
  'cwd',
  'addDirs',
  'permission',
  'systemPrompt',
  'resume',
  'schema',
  'ephemeral',
  'timeoutMs',
  'eventBufferBytes',
  'maxRecordBytes',
  'env',
  'allowApiKeys',
  'requireSubscription',
  'extraArgs',
  'bin',
  'sandbox',
] as const;

export function isPlainObject(value: unknown): value is Record<string, unknown> {
  return (
    typeof value === 'object' &&
    value !== null &&
    !Array.isArray(value) &&
    [Object.prototype, null].includes(Object.getPrototypeOf(value))
  );
}

export function describeInputFieldProblem(name: string, value: unknown, schemaSource = false): string | undefined {
  if (value === undefined) return undefined;
  const enums = { harness: HARNESSES, effort: EFFORTS, permission: PERMISSIONS };
  if (name === 'harness' || name === 'effort' || name === 'permission') {
    const allowed: readonly string[] = enums[name];
    return typeof value === 'string' && allowed.includes(value)
      ? undefined
      : `unknown ${name} "${String(value)}"; expected ${allowed.join(', ')}`;
  }
  if (['description', 'model', 'cwd', 'systemPrompt'].includes(name))
    return typeof value === 'string' ? undefined : `${name} must be a string`;
  if (name === 'bin') return typeof value === 'string' && value !== '' ? undefined : 'bin must be a non-empty string';
  if (name === 'resume')
    return typeof value === 'string' && SESSION_ID_PATTERN.test(value)
      ? undefined
      : "resume must be a session id from an earlier run's result (a UUID)";
  if (['ephemeral', 'allowApiKeys', 'requireSubscription'].includes(name))
    return typeof value === 'boolean' ? undefined : `${name} must be a boolean`;
  if (name === 'eventBufferBytes' || name === 'maxRecordBytes')
    return typeof value === 'number' && Number.isSafeInteger(value) && value > 0
      ? undefined
      : `${name} must be a positive safe integer`;
  if (name === 'timeoutMs')
    return typeof value === 'number' && Number.isFinite(value) && value > 0 && value <= MAX_TIMEOUT_MS
      ? undefined
      : `timeoutMs must be a number greater than zero and at most ${MAX_TIMEOUT_MS}`;
  if (name === 'addDirs' || name === 'extraArgs')
    return isStringArray(value) ? undefined : `${name} must be an array of strings`;
  if (name === 'env')
    return isPlainObject(value) && Object.values(value).every((item) => typeof item === 'string')
      ? undefined
      : 'env must be an object of string values';
  if (name === 'signal') return value instanceof AbortSignal ? undefined : 'signal must be an AbortSignal';
  if (name === 'sandbox') return describeSandboxProblem(value);
  if (name === 'schema') {
    if (schemaSource && typeof value === 'string') return undefined;
    try {
      copySchema(value);
    } catch (error) {
      return (error as Error).message;
    }
  }
  return undefined;
}

export function copySchema(value: unknown): Record<string, unknown> {
  if (!isPlainObject(value)) throw new TypeError('schema must be a JSON object');
  return copyJson(value, new Set()) as Record<string, unknown>;
}

/** Credential forwarding and subscription enforcement are independent explicit choices. */
export function resolveBillingPolicy(spec: Pick<RunSpec, 'allowApiKeys' | 'requireSubscription'>): {
  allowApiKeys: boolean;
  requireSubscription: boolean;
} {
  const allowApiKeys = spec.allowApiKeys === true;
  const requireSubscription = spec.requireSubscription ?? !allowApiKeys;
  return { allowApiKeys, requireSubscription };
}

/** Paths supplied by the library are relative to submission origin, never an agent's working directory. */
export function normalizeRunSpec(spec: RunSpec, origin: string): ResolvedSpec {
  const sandbox = spec.sandbox === false ? undefined : (spec.sandbox ?? { kind: 'docker' });
  return {
    ...spec,
    sandbox: sandbox && {
      ...sandbox,
      ...(sandbox.mounts !== undefined && { mounts: sandbox.mounts.map((dir) => resolve(origin, dir)) }),
    },
    permission: spec.permission ?? 'read-only',
    ...resolveBillingPolicy(spec),
    ...(spec.cwd !== undefined && { cwd: resolve(origin, spec.cwd) }),
    ...(spec.bin?.includes('/') && { bin: resolve(origin, spec.bin) }),
    ...(spec.addDirs !== undefined && { addDirs: spec.addDirs.map((dir) => resolve(origin, dir)) }),
  };
}

export function isDockerHomeName(home: string): boolean {
  return /^[a-zA-Z0-9][a-zA-Z0-9_.-]*$/.test(home);
}

const SANDBOX_KEYS = new Set(['kind', 'image', 'home', 'network', 'cpus', 'memory', 'mounts', 'dockerArgs']);

export function describeSandboxProblem(sandbox: unknown): string | undefined {
  if (sandbox === false) return undefined;
  if (typeof sandbox !== 'object' || sandbox === null || (sandbox as { kind?: unknown }).kind !== 'docker') {
    return 'sandbox must be { kind: "docker", ... } or false for local execution';
  }
  // A misspelt key would otherwise silently fall back to the default home or image, i.e. another identity.
  const unknown = Object.keys(sandbox).find((key) => !SANDBOX_KEYS.has(key));
  if (unknown) return `unknown sandbox key "${unknown}"; known: ${[...SANDBOX_KEYS].join(', ')}`;
  const { image, home, network, cpus, memory, mounts, dockerArgs } = sandbox as Record<string, unknown>;
  for (const [name, value] of Object.entries({ image, network, memory })) {
    if (value !== undefined && (typeof value !== 'string' || value === ''))
      return `sandbox.${name} must be a non-empty string`;
  }
  if (home !== undefined) {
    if (typeof home !== 'string') return 'sandbox.home must be a string';
    if (!isDockerHomeName(home)) return `invalid docker home name "${home}"`;
  }
  if (cpus !== undefined && !(typeof cpus === 'number' && Number.isFinite(cpus) && cpus > 0)) {
    return 'sandbox.cpus must be a positive number';
  }
  if (mounts !== undefined && !isStringArray(mounts)) return 'sandbox.mounts must be an array of strings';
  if (dockerArgs !== undefined && !isStringArray(dockerArgs)) return 'sandbox.dockerArgs must be an array of strings';
  return undefined;
}

export function validateRunSpec(spec: RunSpec): RunError | undefined {
  const fail = (message: string): RunError => ({ kind: 'invalid_spec', message });
  if (typeof spec !== 'object' || spec === null) return fail('spec must be an object');
  if (!HARNESSES.includes(spec.harness))
    return fail(`unknown harness "${spec.harness}"; expected ${HARNESSES.join(', ')}`);
  if (typeof spec.prompt !== 'string' || spec.prompt.trim() === '') return fail('prompt is empty');
  if (spec.resume !== undefined && spec.ephemeral) return fail('resume and ephemeral are mutually exclusive');
  for (const [name, value] of Object.entries(spec)) {
    if (value === undefined) continue;
    const problem = describeInputFieldProblem(name, value);
    if (problem) return fail(problem);
  }
  const sandbox = spec.sandbox || undefined;
  const argvBound = [
    spec.model,
    spec.systemPrompt,
    spec.bin,
    spec.cwd,
    ...(spec.addDirs ?? []),
    ...(spec.extraArgs ?? []),
    ...Object.entries(spec.env ?? {}).flat(),
    sandbox?.image,
    sandbox?.home,
    sandbox?.network,
    sandbox?.memory,
    ...(sandbox?.mounts ?? []),
    ...(sandbox?.dockerArgs ?? []),
  ];
  if (argvBound.some((value) => value?.includes('\0')))
    return fail('arguments and env values cannot contain NUL bytes');
  for (const [name, value] of [
    ['systemPrompt', spec.systemPrompt],
    ['schema', spec.schema === undefined ? undefined : JSON.stringify(spec.schema)],
  ] as const) {
    const bytes = Buffer.byteLength(value ?? '');
    if (bytes > MAX_ARGUMENT_BYTES) {
      return fail(`${name} is ${bytes} bytes; at most ${MAX_ARGUMENT_BYTES} fit in a single command-line argument`);
    }
  }
  return undefined;
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((item) => typeof item === 'string');
}

// Do not silently coerce unsupported values or invoke toJSON: validation and execution must see the same JSON data.
function copyJson(value: unknown, ancestors: Set<object>): unknown {
  if (value === null || typeof value === 'string' || typeof value === 'boolean') return value;
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  if (typeof value !== 'object') throw new TypeError('schema contains a non-JSON value');
  if (ancestors.has(value)) throw new TypeError('schema contains a cycle');
  if (!Array.isArray(value) && ![Object.prototype, null].includes(Object.getPrototypeOf(value))) {
    throw new TypeError('schema must contain only plain JSON objects and arrays');
  }
  ancestors.add(value);
  try {
    if (Array.isArray(value)) {
      return Array.from({ length: value.length }, (_, index) => {
        const descriptor = Object.getOwnPropertyDescriptor(value, String(index));
        if (!descriptor || !('value' in descriptor)) throw new TypeError('schema contains a sparse array or accessor');
        return copyJson(descriptor.value, ancestors);
      });
    }
    const copy: Record<string, unknown> = {};
    for (const key of Reflect.ownKeys(value)) {
      const descriptor = Object.getOwnPropertyDescriptor(value, key)!;
      if (!descriptor.enumerable) continue;
      if (typeof key !== 'string' || !('value' in descriptor))
        throw new TypeError('schema contains a symbol or accessor');
      Object.defineProperty(copy, key, {
        value: copyJson(descriptor.value, ancestors),
        enumerable: true,
        writable: true,
        configurable: true,
      });
    }
    return copy;
  } finally {
    ancestors.delete(value);
  }
}
