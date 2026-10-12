import type { RunError } from '../types.ts';

/** Internal protocol state; transient error events do not imply terminal failure. */
export type ParserState = { status: 'incomplete' } | { status: 'success' } | { status: 'failure'; error: RunError };

export function protocolFailure(provider: string, field: string): Extract<ParserState, { status: 'failure' }> {
  return { status: 'failure', error: { kind: 'agent', message: `${provider} reported a malformed terminal ${field}` } };
}
