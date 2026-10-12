import type { RunError } from '../types.ts';

export function parseJsonLine(line: string): Record<string, unknown> | undefined {
  try {
    return asRecord(JSON.parse(line));
  } catch {
    return undefined;
  }
}

export function asRecord(value: unknown): Record<string, unknown> | undefined {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

export function asString(value: unknown): string | undefined {
  return typeof value === 'string' ? value : undefined;
}

export function asNumber(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined;
}

/** Tool results arrive as a string or as an array of content blocks. */
export function stringifyContent(content: unknown): string {
  if (typeof content === 'string') return content;
  if (Array.isArray(content)) {
    return content.map((block) => asString(asRecord(block)?.text) ?? JSON.stringify(block)).join('\n');
  }
  return content === undefined ? '' : JSON.stringify(content);
}

const AUTH_PATTERN =
  /not logged in|log ?in again|unauthori[sz]ed|\b401\b|authenticat|oauth|invalid api key|token (?:has )?expired/i;
const RATE_LIMIT_PATTERN = /rate.?limit|\b429\b|usage limit|quota|too many requests/i;

export function classifyMessage(message: string): RunError | undefined {
  const text = message.trim();
  if (!text) return undefined;
  if (AUTH_PATTERN.test(text)) return { kind: 'auth', message: text };
  if (RATE_LIMIT_PATTERN.test(text)) return { kind: 'rate_limit', message: text };
  return undefined;
}
