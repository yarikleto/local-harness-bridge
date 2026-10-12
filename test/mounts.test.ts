import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MountSet } from '../src/sandbox/mounts.ts';

const bind = (path: string, mode: 'ro' | 'rw') =>
  `type=bind,source=${path},target=${path}${mode === 'ro' ? ',readonly' : ''}`;
const orders = [
  [0, 1, 2],
  [0, 2, 1],
  [1, 0, 2],
  [1, 2, 0],
  [2, 0, 1],
  [2, 1, 0],
];

test('adding a read-only outer ancestor preserves the read-only leaf beneath a writable parent', () => {
  const mounts = new MountSet();
  mounts.add('/outer/parent', 'rw');
  mounts.add('/outer/parent/leaf', 'ro');
  assert.ok(mounts.toFlags().includes(bind('/outer/parent/leaf', 'ro')));
  mounts.add('/outer', 'ro');
  assert.deepEqual(mounts.toFlags(), [
    '--mount',
    bind('/outer', 'ro'),
    '--mount',
    bind('/outer/parent', 'rw'),
    '--mount',
    bind('/outer/parent/leaf', 'ro'),
  ]);
});

test('all nested permission combinations preserve the nearest ancestor in every insertion order', () => {
  const paths = ['/outer', '/outer/parent', '/outer/parent/leaf'];
  for (const outer of ['ro', 'rw'] as const) {
    for (const parent of ['ro', 'rw'] as const) {
      for (const leaf of ['ro', 'rw'] as const) {
        const modes = [outer, parent, leaf];
        const expected = paths.flatMap((path, i) =>
          i === 0 || modes[i] !== modes[i - 1] ? ['--mount', bind(path, modes[i]!)] : [],
        );
        for (const order of orders) {
          const mounts = new MountSet();
          for (const i of order) mounts.add(paths[i]!, modes[i]!);
          assert.deepEqual(mounts.toFlags(), expected, `${modes.join('/')} in order ${order}`);
        }
      }
    }
  }
});

test('ordinary identical targets normalize paths and choose writable in either insertion order', () => {
  for (const modes of [
    ['ro', 'rw'],
    ['rw', 'ro'],
    ['rw', 'rw'],
    ['ro', 'ro'],
  ] as const) {
    const mounts = new MountSet();
    mounts.add('/outer/./parent/', modes[0]);
    mounts.add('/outer/parent', modes[1]);
    assert.deepEqual(mounts.toFlags(), [
      '--mount',
      bind('/outer/parent', modes.some((mode) => mode === 'rw') ? 'rw' : 'ro'),
    ]);
  }
});

test('root covers children and similarly prefixed siblings do not cover each other', () => {
  const mounts = new MountSet();
  mounts.add('/', 'ro');
  mounts.add('/repo', 'rw');
  mounts.add('/repository', 'ro');
  mounts.add('/repo/child', 'ro');
  mounts.add('/repo/childish', 'rw');
  assert.deepEqual(mounts.toFlags(), [
    '--mount',
    bind('/', 'ro'),
    '--mount',
    bind('/repo', 'rw'),
    '--mount',
    bind('/repo/child', 'ro'),
  ]);
  const siblings = new MountSet();
  siblings.add('/repo', 'ro');
  siblings.add('/repository', 'ro');
  assert.deepEqual(siblings.toFlags(), ['--mount', bind('/repo', 'ro'), '--mount', bind('/repository', 'ro')]);
});

test('mandatory protection rejects writable identical targets and descendants in either order', () => {
  for (const writable of ['/repo/hooks', '/repo/hooks/child']) {
    const ordinaryFirst = new MountSet();
    ordinaryFirst.add(writable, 'rw');
    assert.throws(() => ordinaryFirst.addProtective('/repo/hooks'), /conflicts with mandatory read-only mount/);
    const protectionFirst = new MountSet();
    protectionFirst.addProtective('/repo/hooks');
    assert.throws(() => protectionFirst.add(writable, 'rw'), /conflicts with mandatory read-only mount/);
  }
});

test('protection allows writable ancestors and siblings and identical read-only requests', () => {
  const mounts = new MountSet();
  mounts.add('/repo', 'rw');
  mounts.add('/repo/hooks-other', 'rw');
  mounts.add('/repo/hooks', 'ro');
  mounts.addProtective('/repo/hooks');
  mounts.add('/repo/hooks', 'ro');
  mounts.add('/repo/hooks/child', 'ro');
  assert.deepEqual(mounts.toFlags(), ['--mount', bind('/repo', 'rw'), '--mount', bind('/repo/hooks', 'ro')]);
});
