import { resolve, sep } from 'node:path';

type MountMode = 'ro' | 'rw';

/** Pure bind-mount permission planning; filesystem discovery belongs to the caller. Internal API. */
export class MountSet {
  #mounts = new Map<string, MountMode>();
  #protective = new Set<string>();

  add(path: string, mode: MountMode): void {
    const target = resolve(path);
    if (mode === 'rw') {
      for (const protectedPath of this.#protective) {
        if (within(target, protectedPath)) this.#conflict(target, protectedPath);
      }
    }
    // Ordinary identical targets retain the existing permissive rule, independent of insertion order.
    const current = this.#mounts.get(target);
    this.#mounts.set(target, current === 'rw' || mode === 'rw' ? 'rw' : 'ro');
  }

  /** Mandatory read-only mounts reject writable requests at or inside the protected target. */
  addProtective(path: string): void {
    const target = resolve(path);
    for (const [path, mode] of this.#mounts) {
      if (mode === 'rw' && within(path, target)) this.#conflict(path, target);
    }
    this.#protective.add(target);
    this.#mounts.set(target, 'ro');
  }

  #conflict(writable: string, protective: string): never {
    throw new Error(`writable mount "${writable}" conflicts with mandatory read-only mount "${protective}"`);
  }

  toFlags(): string[] {
    const effective: Array<[string, MountMode]> = [];
    const flags: string[] = [];
    // Lexical order places a parent before its children. Only emitted mounts define effective permissions.
    for (const [path, mode] of [...this.#mounts].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))) {
      const ancestor = effective.findLast(([other]) => within(path, other));
      // The nearest ancestor, rather than any equally-permissive ancestor, determines access here.
      if (ancestor?.[1] === mode) continue;
      effective.push([path, mode]);
      flags.push('--mount', bindMount(path, mode));
    }
    return flags;
  }
}

function within(path: string, ancestor: string): boolean {
  return path === ancestor || path.startsWith(ancestor.endsWith(sep) ? ancestor : ancestor + sep);
}

/** `--mount` fields are CSV; unlike `-v`, colons in a path are unambiguous. */
function bindMount(path: string, mode: MountMode): string {
  const field = (text: string) => (/[",]/.test(text) ? `"${text.replaceAll('"', '""')}"` : text);
  return ['type=bind', field(`source=${path}`), field(`target=${path}`), ...(mode === 'ro' ? ['readonly'] : [])].join(
    ',',
  );
}
