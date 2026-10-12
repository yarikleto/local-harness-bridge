import type { AgentEvent, Harness, ParsedOutcome, RunError, StreamParser } from '../types.ts';

/** Preserve unexpected parser faults as diagnostics; ordinary extensions remain parser-owned. */
export function guardParser(parser: StreamParser, harness: Harness): StreamParser {
  let fault: RunError | undefined;
  const recordFault = (phase: string, cause: unknown): RunError => {
    fault ??= {
      kind: 'agent',
      message: `${harness} parser ${phase} failed: ${cause instanceof Error ? cause.message : String(cause)}`,
    };
    return fault;
  };
  return {
    parseLine(line): AgentEvent[] {
      try {
        return parser.parseLine(line);
      } catch (cause) {
        const alreadyReported = fault !== undefined;
        const error = recordFault('parseLine', cause);
        return [...(alreadyReported ? [] : [{ type: 'error' as const, error }]), { type: 'unknown', raw: line }];
      }
    },
    finish(): ParsedOutcome {
      try {
        const outcome = parser.finish();
        return fault ? { ...outcome, error: outcome.error ?? fault } : outcome;
      } catch (cause) {
        return { text: '', error: recordFault('finish', cause), sawTerminalEvent: false };
      }
    },
  };
}
