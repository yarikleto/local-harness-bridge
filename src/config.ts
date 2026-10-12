import { readFile } from 'node:fs/promises';
import { homedir } from 'node:os';
import { dirname, isAbsolute, join, resolve } from 'node:path';
import { copySchema, describeInputFieldProblem, isPlainObject, PROFILE_KEYS, validateRunSpec } from './input-rules.ts';
import type { RunSpec } from './types.ts';

/** Everything a run can preset; the prompt always comes from the caller. */
export type Profile = Partial<Omit<RunSpec, 'prompt' | 'signal' | 'schema'>> & {
  description?: string;
  /** Inline JSON Schema, or a path to one relative to the config file. */
  schema?: Record<string, unknown> | string;
};

export interface BridgeConfig {
  defaults: Profile;
  profiles: Record<string, Profile>;
}

export interface LoadConfigOptions {
  /** Paths that must exist; any other missing path is skipped. */
  required?: string[];
}

export class ConfigError extends Error {}

/**
 * The user's config, then an explicitly named file layered on top. Nothing is picked up from the working directory:
 * a config file inside a repository an agent works on could otherwise swap `bin`, inject API keys or widen permissions.
 */
export function configPaths(cwd: string, env: NodeJS.ProcessEnv, explicit?: string): string[] {
  const configHome = env.XDG_CONFIG_HOME || join(homedir(), '.config');
  const paths = [join(configHome, 'llm-bridge', 'config.json')];
  const chosen = explicit ?? env.LLMB_CONFIG;
  if (chosen) paths.push(resolve(cwd, chosen));
  return paths;
}

export async function loadConfig(
  paths: string[],
  { required = [] }: LoadConfigOptions = {},
): Promise<{ config: BridgeConfig; sources: string[] }> {
  const config: BridgeConfig = { defaults: {}, profiles: emptyProfiles() };
  const sources: string[] = [];
  for (const path of paths) {
    const text = await readFile(path, 'utf8').catch((error: NodeJS.ErrnoException) => {
      if (error.code === 'ENOENT' && !required.includes(path)) return undefined;
      throw new ConfigError(`cannot read ${path}: ${error.message}`);
    });
    if (text === undefined) continue;
    sources.push(path);
    const parsed = parseConfigFile(path, text);
    config.defaults = layerProfile(config.defaults, parsed.defaults);
    for (const [name, profile] of Object.entries(parsed.profiles)) {
      config.profiles[name] = layerProfile(config.profiles[name], profile);
    }
  }
  return { config, sources };
}

function layerProfile(base: Profile | undefined, over: Profile): Profile {
  const merged = { ...base, ...over };
  if (base?.env && over.env) merged.env = { ...base.env, ...over.env };
  return merged;
}

// Profile names come from user JSON; a null prototype keeps "constructor" or "__proto__" from resolving to Object's.
function emptyProfiles(): Record<string, Profile> {
  return Object.create(null) as Record<string, Profile>;
}

function parseConfigFile(path: string, text: string): BridgeConfig {
  let data: unknown;
  try {
    data = JSON.parse(text);
  } catch (error) {
    throw new ConfigError(`${path}: invalid JSON: ${(error as Error).message}`);
  }
  if (!isPlainObject(data)) throw new ConfigError(`${path}: expected a JSON object`);
  for (const key of Object.keys(data)) {
    if (key !== 'defaults' && key !== 'profiles' && key !== '$schema') {
      throw new ConfigError(`${path}: unknown top-level key "${key}"; expected defaults, profiles`);
    }
  }
  const baseDir = dirname(path);
  const defaults = data.defaults === undefined ? {} : checkProfile(path, 'defaults', data.defaults, baseDir);
  const profiles = emptyProfiles();
  if (data.profiles !== undefined) {
    if (!isPlainObject(data.profiles)) throw new ConfigError(`${path}: "profiles" must be an object`);
    for (const [name, profile] of Object.entries(data.profiles)) {
      profiles[name] = checkProfile(path, `profiles.${name}`, profile, baseDir);
    }
  }
  return { defaults, profiles };
}

function checkProfile(path: string, where: string, value: unknown, baseDir: string): Profile {
  if (!isPlainObject(value)) throw new ConfigError(`${path}: ${where} must be an object`);
  assertProfile(value, path, where);
  // Relative paths mean "relative to the config file", not to wherever the caller happens to run.
  const profile: Profile = { ...value };
  if (typeof profile.cwd === 'string') profile.cwd = resolve(baseDir, profile.cwd);
  // A bare name is looked up on PATH; only a path is anchored to the config file.
  if (typeof profile.bin === 'string' && profile.bin.includes('/')) profile.bin = resolve(baseDir, profile.bin);
  if (Array.isArray(profile.addDirs)) profile.addDirs = profile.addDirs.map((dir) => resolve(baseDir, dir));
  if (profile.sandbox && Array.isArray(profile.sandbox.mounts)) {
    profile.sandbox = { ...profile.sandbox, mounts: profile.sandbox.mounts.map((dir) => resolve(baseDir, dir)) };
  }
  if (typeof profile.schema === 'string' && !isInlineJson(profile.schema) && !isAbsolute(profile.schema)) {
    profile.schema = resolve(baseDir, profile.schema);
  }
  return profile;
}

/** Layers defaults, then the named profile, then explicit overrides; `env` maps merge key by key. */
export async function resolveSpec(
  config: BridgeConfig,
  profileName: string | undefined,
  overrides: Partial<RunSpec> & { prompt: string },
): Promise<RunSpec> {
  let profile: Profile = {};
  if (profileName !== undefined) {
    const found = Object.hasOwn(config.profiles, profileName) ? config.profiles[profileName] : undefined;
    if (!found) {
      const known = Object.keys(config.profiles);
      throw new ConfigError(
        `unknown profile "${profileName}"${known.length ? `; known: ${known.join(', ')}` : '; no profiles configured'}`,
      );
    }
    profile = found;
  }
  const { description: _d1, ...defaults } = config.defaults;
  const { description: _d2, ...chosen } = profile;
  const defined = Object.fromEntries(Object.entries(overrides).filter(([, value]) => value !== undefined));
  const merged = { ...defaults, ...chosen, ...defined } as RunSpec & { schema?: unknown };
  const env = { ...defaults.env, ...chosen.env, ...overrides.env };
  if (Object.keys(env).length > 0) merged.env = env;
  if (merged.harness === undefined) {
    throw new ConfigError('no harness given; pass --harness, or pick a profile that sets one');
  }
  if (typeof merged.schema === 'string') merged.schema = await loadSchema(merged.schema);
  const problem = validateRunSpec(merged);
  if (problem) throw new ConfigError(problem.message);
  return merged;
}

/** Accepts inline JSON or a path to a JSON file. */
export async function loadSchema(source: string): Promise<Record<string, unknown>> {
  const text = isInlineJson(source)
    ? source
    : await readFile(source, 'utf8').catch((error: Error) => {
        throw new ConfigError(`cannot read schema ${source}: ${error.message}`);
      });
  let schema: unknown;
  try {
    schema = JSON.parse(text);
  } catch (error) {
    throw new ConfigError(`schema is not valid JSON: ${(error as Error).message}`);
  }
  try {
    return copySchema(schema);
  } catch (error) {
    throw new ConfigError((error as Error).message);
  }
}

function isInlineJson(source: string): boolean {
  return source.trimStart().startsWith('{');
}

/** Partial profiles share field rules but may omit required fields and override cross-field choices later. */
function assertProfile(value: Record<string, unknown>, path: string, where: string): asserts value is Profile {
  for (const [key, field] of Object.entries(value)) {
    if (!(PROFILE_KEYS as readonly string[]).includes(key)) {
      throw new ConfigError(`${path}: ${where} has unknown key "${key}"; known keys: ${PROFILE_KEYS.join(', ')}`);
    }
    const problem = describeInputFieldProblem(key, field, true);
    if (problem) {
      if (key === 'sandbox') throw new ConfigError(`${path}: ${where}.sandbox: ${problem}`);
      throw new ConfigError(`${path}: ${where}.${problem}`);
    }
  }
}
