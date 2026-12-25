import { createNotation, memberName } from './notation.mjs';

const HEADER = `// biome-ignore-all format: generated
// Written by scripts/generate-protocol.mjs from docs/protocol/v1.schema.json. Do not edit.
`;

/** TypeScript declarations of every definition in the schema. */
export function wireTypes(schema) {
  const typeOf = createNotation(schema, {
    integer: 'number',
    any: 'unknown',
    map: (value) => `Record<string, ${value}>`,
    isNamed: () => true,
  });
  const declare = ([name, node]) => {
    if (!node.properties) return `export type ${name} = ${typeOf(node)};`;
    const members = Object.entries(node.properties).map(
      ([member, value]) => `  ${memberName(node, member)}: ${typeOf(value)};`,
    );
    return [`export interface ${name} {`, ...members, '}'].join('\n');
  };
  return `${[HEADER.trimEnd(), ...Object.entries(schema.$defs).map(declare)].join('\n\n')}\n`;
}
