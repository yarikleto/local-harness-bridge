import type { RunError, RunSpec } from './types.ts';

export interface RunSnapshot {
  spec: RunSpec;
  error?: RunError;
  origin: string;
}

/** Copy wire data at submission; the cancellation signal keeps its live identity. */
export function snapshotRunSpec(input: RunSpec): RunSnapshot {
  const origin = process.cwd();
  let spec = input;
  try {
    if (!isPlainObject(input)) throw new TypeError('spec must be a plain object');
    const { signal, ...data } = input;
    if (signal !== undefined && !(signal instanceof AbortSignal)) throw new TypeError('signal must be an AbortSignal');
    if (input.schema !== undefined && !isPlainObject(input.schema)) throw new TypeError('schema must be a JSON object');
    // Optional fields may be undefined, but schema data must never be silently changed by serialization.
    if (input.schema !== undefined) copyJson(input.schema, new Set(), false);
    spec = { ...(copyJson(data, new Set(), true) as Omit<RunSpec, 'signal'>), ...(signal && { signal }) };
    if (spec.cwd === undefined) spec.cwd = origin;
    if (
      spec.eventBufferBytes !== undefined &&
      (!Number.isSafeInteger(spec.eventBufferBytes) || spec.eventBufferBytes <= 0)
    ) {
      throw new TypeError('eventBufferBytes must be a positive safe integer');
    }
    return { spec, origin };
  } catch (error) {
    return {
      spec,
      origin,
      error: { kind: 'invalid_spec', message: error instanceof Error ? error.message : String(error) },
    };
  }
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return (
    typeof value === 'object' &&
    value !== null &&
    !Array.isArray(value) &&
    [Object.prototype, null].includes(Object.getPrototypeOf(value))
  );
}

function copyJson(value: unknown, ancestors: Set<object>, allowUndefined: boolean): unknown {
  if (value === null || typeof value === 'string' || typeof value === 'boolean') return value;
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  if (typeof value !== 'object') throw new TypeError('spec contains a non-JSON value');
  if (ancestors.has(value)) throw new TypeError('spec contains a cycle');
  if (!Array.isArray(value) && !isPlainObject(value)) throw new TypeError('spec must contain only plain JSON data');
  ancestors.add(value);
  try {
    if (Array.isArray(value)) {
      return Array.from({ length: value.length }, (_, index) => {
        const descriptor = Object.getOwnPropertyDescriptor(value, String(index));
        if (!descriptor || !('value' in descriptor)) throw new TypeError('spec contains a sparse array or accessor');
        return copyJson(descriptor.value, ancestors, allowUndefined);
      });
    }
    const copy: Record<string, unknown> = {};
    for (const key of Reflect.ownKeys(value)) {
      const descriptor = Object.getOwnPropertyDescriptor(value, key)!;
      if (!descriptor.enumerable) continue;
      if (typeof key !== 'string' || !('value' in descriptor))
        throw new TypeError('spec contains a symbol or accessor');
      if (descriptor.value === undefined && allowUndefined) continue;
      Object.defineProperty(copy, key, {
        value: copyJson(descriptor.value, ancestors, allowUndefined),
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
