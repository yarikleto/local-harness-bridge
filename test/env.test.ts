import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { buildChildEnv } from '../src/env.ts';

const parent = {
  PATH: '/usr/bin',
  HOME: '/home/me',
  CLAUDECODE: '1',
  CLAUDE_CODE_ENTRYPOINT: 'sdk-ts',
  CLAUDE_CODE_SESSION_ID: 'abc',
  CLAUDE_AGENT_SDK_VERSION: '1.0',
  CLAUDE_PID: '42',
  CLAUDE_EFFORT: 'high',
  AI_AGENT: 'claude',
  CLAUDE_CODE_OAUTH_TOKEN: 'subscription-token',
  CLAUDE_CONFIG_DIR: '/home/me/.claude-alt',
  ANTHROPIC_API_KEY: 'sk-ant-fake-000',
  ANTHROPIC_AUTH_TOKEN: 'tok',
  ANTHROPIC_BASE_URL: 'http://proxy',
  OPENAI_API_KEY: 'sk-fake',
  OPENAI_BASE_URL: 'http://proxy',
  CODEX_API_KEY: 'sk-fake',
  GIT_DIR: '/repo/.git',
  GIT_INDEX_FILE: '/repo/.git/index',
  GIT_WORK_TREE: '/repo',
  GIT_OBJECT_DIRECTORY: '/repo/.git/objects',
  GIT_PREFIX: 'sub/',
  GIT_EDITOR: 'vim',
  UNSET: undefined,
} satisfies NodeJS.ProcessEnv;

describe('buildChildEnv', () => {
  it('strips the host Claude Code session markers but keeps the subscription token and user config', () => {
    const env = buildChildEnv(parent);
    for (const key of [
      'CLAUDECODE',
      'CLAUDE_CODE_ENTRYPOINT',
      'CLAUDE_CODE_SESSION_ID',
      'CLAUDE_AGENT_SDK_VERSION',
      'CLAUDE_PID',
      'CLAUDE_EFFORT',
      'AI_AGENT',
    ]) {
      assert.equal(env[key], undefined, `${key} leaked`);
    }
    assert.equal(env.CLAUDE_CODE_OAUTH_TOKEN, 'subscription-token');
    assert.equal(env.CLAUDE_CONFIG_DIR, '/home/me/.claude-alt');
    assert.equal(env.PATH, '/usr/bin');
    assert.equal(env.HOME, '/home/me');
  });

  it('strips provider API keys and endpoints by default', () => {
    const env = buildChildEnv(parent);
    for (const key of [
      'ANTHROPIC_API_KEY',
      'ANTHROPIC_AUTH_TOKEN',
      'ANTHROPIC_BASE_URL',
      'OPENAI_API_KEY',
      'OPENAI_BASE_URL',
      'CODEX_API_KEY',
    ]) {
      assert.equal(env[key], undefined, `${key} leaked`);
    }
  });

  it('drops provider keys passed explicitly, so a profile env cannot switch billing to the API', () => {
    const env = buildChildEnv(parent, {
      extra: { CODEX_API_KEY: 'sk-x', ANTHROPIC_API_KEY: 'sk-ant-x', KEEP_ME: '1' },
    });
    assert.equal(env.CODEX_API_KEY, undefined);
    assert.equal(env.ANTHROPIC_API_KEY, undefined);
    assert.equal(env.KEEP_ME, '1');
    assert.equal(buildChildEnv(parent, { allowApiKeys: true, extra: { CODEX_API_KEY: 'sk-x' } }).CODEX_API_KEY, 'sk-x');
  });

  it('passes API keys through when allowApiKeys is set', () => {
    const env = buildChildEnv(parent, { allowApiKeys: true });
    assert.equal(env.ANTHROPIC_API_KEY, 'sk-ant-fake-000');
    assert.equal(env.OPENAI_API_KEY, 'sk-fake');
    assert.equal(env.CLAUDECODE, undefined, 'allowApiKeys must not let host markers through');
  });

  it('strips git variables that would redirect the agent to another repository', () => {
    const env = buildChildEnv(parent);
    for (const key of ['GIT_DIR', 'GIT_INDEX_FILE', 'GIT_WORK_TREE', 'GIT_OBJECT_DIRECTORY', 'GIT_PREFIX']) {
      assert.equal(env[key], undefined, `${key} leaked`);
    }
    assert.equal(env.GIT_EDITOR, 'vim');
  });

  it('lets extra env win over both the parent and the strip list', () => {
    const env = buildChildEnv(parent, { extra: { HOME: '/elsewhere', GIT_DIR: '/explicit/.git', NEW_VAR: 'x' } });
    assert.equal(env.HOME, '/elsewhere');
    assert.equal(env.GIT_DIR, '/explicit/.git');
    assert.equal(env.NEW_VAR, 'x');
  });

  it('drops undefined values and leaves the parent untouched', () => {
    const copy = { ...parent };
    const env = buildChildEnv(parent);
    assert.equal('UNSET' in env, false);
    assert.deepEqual(parent, copy);
  });
});
