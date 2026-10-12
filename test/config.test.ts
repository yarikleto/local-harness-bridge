import assert from 'node:assert/strict';
import { mkdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { ConfigError, configPaths, loadConfig, loadSchema, resolveSpec, type BridgeConfig } from '../src/config.ts';
import { withTempDir } from './helpers/fake.ts';

async function writeJson(path: string, value: unknown): Promise<string> {
  await writeFile(path, typeof value === 'string' ? value : JSON.stringify(value));
  return path;
}

function emptyConfig(): BridgeConfig {
  return { defaults: {}, profiles: {} };
}

describe('configPaths', () => {
  it('lists the user config, then the explicit file, and nothing from the working directory', () => {
    const paths = configPaths('/work/proj', { XDG_CONFIG_HOME: '/xdg' }, 'extra.json');
    assert.deepEqual(paths, ['/xdg/llm-bridge/config.json', '/work/proj/extra.json']);
    assert.deepEqual(configPaths('/work/proj', { XDG_CONFIG_HOME: '/xdg' }), ['/xdg/llm-bridge/config.json']);
  });

  it('falls back to LLMB_CONFIG and to ~/.config', () => {
    const paths = configPaths('/work', { LLMB_CONFIG: '/abs/c.json' });
    assert.equal(paths.length, 2);
    assert.match(paths[0]!, /\.config\/llm-bridge\/config\.json$/);
    assert.equal(paths[1], '/abs/c.json');
  });
});

describe('loadConfig', () => {
  it('layers files in order, later ones winning, and records which were found', async () => {
    await withTempDir(async (dir) => {
      const user = await writeJson(join(dir, 'user.json'), {
        defaults: { harness: 'claude', model: 'haiku', permission: 'read-only' },
        profiles: { review: { model: 'opus', description: 'from user' } },
      });
      const project = await writeJson(join(dir, 'project.json'), {
        $schema: 'https://example.invalid/schema.json',
        defaults: { model: 'sonnet' },
        profiles: { review: { permission: 'edit' } },
      });
      const { config, sources } = await loadConfig([user, join(dir, 'missing.json'), project]);
      assert.deepEqual(sources, [user, project]);
      assert.equal(config.defaults.model, 'sonnet');
      assert.equal(config.defaults.harness, 'claude');
      assert.deepEqual(config.profiles.review, { model: 'opus', description: 'from user', permission: 'edit' });
    });
  });

  it('merges env maps across files key by key', async () => {
    await withTempDir(async (dir) => {
      const user = await writeJson(join(dir, 'user.json'), {
        defaults: { env: { A: 'user', B: 'user' } },
        profiles: { p: { env: { X: 'user' } } },
      });
      const project = await writeJson(join(dir, 'project.json'), {
        defaults: { env: { B: 'project' } },
        profiles: { p: { env: { Y: 'project' } } },
      });
      const { config } = await loadConfig([user, project]);
      assert.deepEqual(config.defaults.env, { A: 'user', B: 'project' });
      assert.deepEqual(config.profiles.p?.env, { X: 'user', Y: 'project' });
    });
  });

  it('rejects unknown keys naming the file, the place and the key', async () => {
    await withTempDir(async (dir) => {
      const top = await writeJson(join(dir, 'top.json'), { default: {} });
      await assert.rejects(loadConfig([top]), (error: Error) => {
        assert.ok(error instanceof ConfigError);
        assert.match(error.message, new RegExp(`${top}: unknown top-level key "default"`));
        return true;
      });
      const nested = await writeJson(join(dir, 'nested.json'), { profiles: { fast: { modle: 'haiku' } } });
      await assert.rejects(
        loadConfig([nested]),
        /nested\.json: profiles\.fast has unknown key "modle"; known keys: .*model/,
      );
    });
  });

  it('rejects values of the wrong type instead of misreading them later', async () => {
    await withTempDir(async (dir) => {
      const cases: [unknown, RegExp][] = [
        [{ defaults: { addDirs: 'lib' } }, /defaults\.addDirs must be an array of strings/],
        [{ defaults: { env: { N: 1 } } }, /defaults\.env must be an object of string values/],
        [{ profiles: { p: { timeoutMs: '90s' } } }, /profiles\.p\.timeoutMs must be a number/],
        [{ profiles: { p: { extraArgs: '--x' } } }, /profiles\.p\.extraArgs must be an array of strings/],
        [{ profiles: [] }, /"profiles" must be an object/],
        [{ defaults: 'x' }, /defaults must be an object/],
        ['[]', /expected a JSON object/],
        ['{ nope', /invalid JSON/],
      ];
      for (const [index, [content, message]] of cases.entries()) {
        const path = await writeJson(join(dir, `bad-${index}.json`), content);
        await assert.rejects(loadConfig([path]), message);
      }
    });
  });

  it('accepts requireSubscription in a profile', async () => {
    await withTempDir(async (dir) => {
      const path = await writeJson(join(dir, 'c.json'), { defaults: { requireSubscription: true } });
      const { config } = await loadConfig([path]);
      assert.equal(config.defaults.requireSubscription, true);
    });
  });

  it('resolves relative cwd, addDirs and schema paths against the config file directory', async () => {
    await withTempDir(async (dir) => {
      const configDir = join(dir, 'conf');
      await mkdir(configDir);
      const path = await writeJson(join(configDir, 'c.json'), {
        defaults: { cwd: 'proj', addDirs: ['../shared', '/abs/lib'], schema: 'schemas/answer.json' },
        profiles: { inline: { schema: '{"type":"object"}' }, absolute: { schema: '/abs/schema.json' } },
      });
      const { config } = await loadConfig([path]);
      assert.equal(config.defaults.cwd, join(configDir, 'proj'));
      assert.deepEqual(config.defaults.addDirs, [join(dir, 'shared'), '/abs/lib']);
      assert.equal(config.defaults.schema, join(configDir, 'schemas', 'answer.json'));
      assert.equal(config.profiles.inline?.schema, '{"type":"object"}');
      assert.equal(config.profiles.absolute?.schema, '/abs/schema.json');
    });
  });

  it('skips missing default locations but fails on a missing required file', async () => {
    await withTempDir(async (dir) => {
      const missing = join(dir, 'nope.json');
      assert.deepEqual((await loadConfig([missing])).sources, []);
      await assert.rejects(loadConfig([missing], { required: [missing] }), (error: Error) => {
        assert.ok(error instanceof ConfigError);
        assert.match(error.message, /cannot read .*nope\.json/);
        return true;
      });
    });
  });

  it('treats profile names that collide with Object.prototype as ordinary names', async () => {
    await withTempDir(async (dir) => {
      const path = await writeJson(
        join(dir, 'c.json'),
        '{"profiles": {"__proto__": {"model": "x"}, "real": {"model": "y"}}}',
      );
      const { config } = await loadConfig([path]);
      assert.deepEqual(Object.keys(config.profiles).sort(), ['__proto__', 'real']);
      assert.equal(config.profiles['__proto__']?.model, 'x');
      await assert.rejects(
        resolveSpec(config, 'constructor', { prompt: 'p', harness: 'claude' }),
        /unknown profile "constructor"/,
      );
      const spec = await resolveSpec(config, '__proto__', { prompt: 'p', harness: 'claude' });
      assert.equal(spec.model, 'x');
    });
  });
});

describe('resolveSpec', () => {
  it('layers defaults, then the profile, then explicit overrides that are defined', async () => {
    const config: BridgeConfig = {
      defaults: { harness: 'claude', model: 'haiku', permission: 'read-only', description: 'ignored' },
      profiles: { fix: { model: 'sonnet', permission: 'edit', timeoutMs: 1000, description: 'ignored too' } },
    };
    const spec = await resolveSpec(config, 'fix', { prompt: 'go', model: undefined, timeoutMs: 5000 });
    assert.deepEqual(spec, { harness: 'claude', model: 'sonnet', permission: 'edit', timeoutMs: 5000, prompt: 'go' });
  });

  it('merges env from defaults, profile and overrides key by key', async () => {
    const config: BridgeConfig = {
      defaults: { harness: 'codex', env: { A: 'defaults', B: 'defaults', C: 'defaults' } },
      profiles: { p: { env: { B: 'profile', C: 'profile' } } },
    };
    const spec = await resolveSpec(config, 'p', { prompt: 'x', env: { C: 'override' } });
    assert.deepEqual(spec.env, { A: 'defaults', B: 'profile', C: 'override' });
  });

  it('names the known profiles when the requested one does not exist', async () => {
    const config: BridgeConfig = { defaults: { harness: 'claude' }, profiles: { a: {}, b: {} } };
    await assert.rejects(resolveSpec(config, 'c', { prompt: 'x' }), /unknown profile "c"; known: a, b/);
    await assert.rejects(resolveSpec(emptyConfig(), 'c', { prompt: 'x', harness: 'claude' }), /no profiles configured/);
  });

  it('demands a harness from somewhere', async () => {
    await assert.rejects(resolveSpec(emptyConfig(), undefined, { prompt: 'x' }), (error: Error) => {
      assert.ok(error instanceof ConfigError);
      assert.match(error.message, /no harness given; pass --harness/);
      return true;
    });
  });

  it('loads a schema file named by the profile', async () => {
    await withTempDir(async (dir) => {
      const schemaPath = await writeJson(join(dir, 'schema.json'), { type: 'object', required: ['a'] });
      const config: BridgeConfig = { defaults: { harness: 'claude', schema: schemaPath }, profiles: {} };
      const spec = await resolveSpec(config, undefined, { prompt: 'x' });
      assert.deepEqual(spec.schema, { type: 'object', required: ['a'] });
    });
  });
});

describe('loadSchema', () => {
  it('accepts inline JSON or a file and insists on an object', async () => {
    assert.deepEqual(await loadSchema('  {"type":"object"}'), { type: 'object' });
    await assert.rejects(loadSchema('/nonexistent/schema.json'), /cannot read schema/);
    await withTempDir(async (dir) => {
      const arrayPath = await writeJson(join(dir, 'array.json'), '[1]');
      await assert.rejects(loadSchema(arrayPath), /schema must be a JSON object/);
      const brokenPath = await writeJson(join(dir, 'broken.json'), '{"a":');
      await assert.rejects(loadSchema(brokenPath), /schema is not valid JSON/);
    });
  });
});

describe('config: sandbox and bin', () => {
  it('rejects a misspelt sandbox key instead of silently using the default identity', async () => {
    await withTempDir(async (dir) => {
      const path = join(dir, 'c.json');
      await writeFile(path, JSON.stringify({ profiles: { coder: { sandbox: { kind: 'docker', hom: 'coder' } } } }));
      await assert.rejects(loadConfig([path]), /profiles\.coder\.sandbox: unknown sandbox key "hom"/);
    });
  });

  it('anchors a path-like bin to the config file and leaves a bare name for PATH lookup', async () => {
    await withTempDir(async (dir) => {
      const path = join(dir, 'c.json');
      await writeFile(path, JSON.stringify({ profiles: { a: { bin: './bin/claude' }, b: { bin: 'claude' } } }));
      const { config } = await loadConfig([path]);
      assert.equal(config.profiles.a?.bin, join(dir, 'bin', 'claude'));
      assert.equal(config.profiles.b?.bin, 'claude');
    });
  });
});

it('config retains explicit local selection and permits Docker/local overrides', async () => {
  await withTempDir(async (dir) => {
    const path = join(dir, 'c.json');
    await writeFile(
      path,
      JSON.stringify({
        profiles: {
          local: { harness: 'codex', sandbox: false },
          docker: { harness: 'codex', sandbox: { kind: 'docker', home: 'profile' } },
        },
      }),
    );
    const { config } = await loadConfig([path]);
    assert.equal((await resolveSpec(config, 'local', { prompt: 'hello' })).sandbox, false);
    assert.deepEqual((await resolveSpec(config, 'local', { prompt: 'hello', sandbox: { kind: 'docker' } })).sandbox, {
      kind: 'docker',
    });
    assert.equal((await resolveSpec(config, 'docker', { prompt: 'hello', sandbox: false })).sandbox, false);
  });
});
