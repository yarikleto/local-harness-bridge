import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  asNumber,
  asRecord,
  asString,
  classifyMessage,
  parseJsonLine,
  stringifyContent,
} from '../src/adapters/util.ts';

describe('parseJsonLine', () => {
  it('returns objects and rejects everything else', () => {
    assert.deepEqual(parseJsonLine('{"type":"x","n":1}'), { type: 'x', n: 1 });
    assert.equal(parseJsonLine('[1,2]'), undefined);
    assert.equal(parseJsonLine('42'), undefined);
    assert.equal(parseJsonLine('null'), undefined);
    assert.equal(parseJsonLine('not json'), undefined);
    assert.equal(parseJsonLine('{"truncated":'), undefined);
  });
});

describe('narrowing helpers', () => {
  it('asRecord accepts only plain objects', () => {
    assert.deepEqual(asRecord({ a: 1 }), { a: 1 });
    assert.equal(asRecord([]), undefined);
    assert.equal(asRecord(null), undefined);
    assert.equal(asRecord('x'), undefined);
  });

  it('asString and asNumber reject other types and non-finite numbers', () => {
    assert.equal(asString('x'), 'x');
    assert.equal(asString(1), undefined);
    assert.equal(asNumber(3.5), 3.5);
    assert.equal(asNumber(Number.NaN), undefined);
    assert.equal(asNumber(Number.POSITIVE_INFINITY), undefined);
    assert.equal(asNumber('3'), undefined);
  });
});

describe('stringifyContent', () => {
  it('flattens strings, text blocks and other values', () => {
    assert.equal(stringifyContent('plain'), 'plain');
    assert.equal(
      stringifyContent([
        { type: 'text', text: 'a' },
        { type: 'text', text: 'b' },
      ]),
      'a\nb',
    );
    assert.equal(stringifyContent([{ type: 'image', source: 'x' }]), '{"type":"image","source":"x"}');
    assert.equal(stringifyContent(undefined), '');
    assert.equal(stringifyContent({ k: 1 }), '{"k":1}');
  });
});

describe('classifyMessage', () => {
  it('recognises auth failures', () => {
    for (const message of [
      'Not logged in · Please run /login',
      'Invalid API key · Please run /login',
      'Failed to authenticate: OAuth session expired and could not be refreshed',
      'unexpected status 401 Unauthorized: Missing bearer or basic authentication in header',
      'Your token has expired, log in again',
    ]) {
      assert.equal(classifyMessage(message)?.kind, 'auth', message);
    }
  });

  it('recognises rate limits', () => {
    for (const message of [
      'API Error: 429 Too Many Requests',
      "You've hit your usage limit",
      'rate_limit_exceeded',
      'quota exceeded',
    ]) {
      assert.equal(classifyMessage(message)?.kind, 'rate_limit', message);
    }
  });

  it('leaves everything else unclassified and trims the message', () => {
    assert.equal(classifyMessage(''), undefined);
    assert.equal(classifyMessage('   \n'), undefined);
    assert.equal(classifyMessage('segmentation fault'), undefined);
    assert.deepEqual(classifyMessage('  Not logged in  \n'), { kind: 'auth', message: 'Not logged in' });
  });
});
