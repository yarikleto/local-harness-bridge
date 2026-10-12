import type { Adapter, Harness } from '../types.ts';
import { getProvider } from '../providers.ts';

/** Compatibility entry point; provider metadata and interpretation live together. */
export function getAdapter(harness: Harness): Adapter {
  return getProvider(harness).adapter;
}
