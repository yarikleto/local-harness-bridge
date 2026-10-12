import { copySchema } from './input-rules.ts';
import type { RunError, RunSpec } from './types.ts';

/** Owned submission data; AbortSignal deliberately retains its live identity. */
export interface RunSnapshot {
  spec: RunSpec;
  error?: RunError;
  /** Submission origin retained even if process.cwd changes while queued. */
  origin?: string;
}

export function snapshotRunSpec(input: RunSpec): RunSnapshot {
  const origin = process.cwd();
  let spec = input;
  try {
    if (typeof input !== 'object' || input === null) return { spec: input, origin };
    spec = { ...input };
    if (Array.isArray(spec.addDirs)) spec.addDirs = [...spec.addDirs];
    if (Array.isArray(spec.extraArgs)) spec.extraArgs = [...spec.extraArgs];
    if (spec.env && typeof spec.env === 'object' && !Array.isArray(spec.env)) spec.env = { ...spec.env };
    if (spec.sandbox && typeof spec.sandbox === 'object') {
      spec.sandbox = { ...spec.sandbox };
      if (Array.isArray(spec.sandbox.mounts)) spec.sandbox.mounts = [...spec.sandbox.mounts];
      if (Array.isArray(spec.sandbox.dockerArgs)) spec.sandbox.dockerArgs = [...spec.sandbox.dockerArgs];
    }
    if (spec.schema !== undefined) {
      spec.schema = copySchema(spec.schema);
    }
    return { spec, origin };
  } catch (error) {
    return {
      spec,
      origin,
      error: {
        kind: 'invalid_spec',
        message: `could not snapshot spec: ${error instanceof Error ? error.message : String(error)}`,
      },
    };
  }
}
