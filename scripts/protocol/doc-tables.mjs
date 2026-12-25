import assert from 'node:assert/strict';
import { createNotation, definitionName, memberName, resolve } from './notation.mjs';

const BLOCK = /(<!-- schema:(\w+) -->\n)[\s\S]*?(<!-- \/schema -->)/g;
/** Definitions that the document explains in words, because a table would repeat another one. */
const DESCRIBED_IN_WORDS = ['Profile'];
/** Limits that a table states when the description does not. */
const LIMITS = {
  minimum: (limit) => (limit === 0 ? 'Not negative.' : `At least ${limit}.`),
  maximum: (limit) => `At most ${limit}.`,
  maxLength: (limit) => `At most ${limit} characters.`,
  maxItems: (limit) => `At most ${limit} entries.`,
};

/** Rewrites the table after each `schema:<definition>` marker, and fails if an object has no table. */
export function documentTables(schema, markdown) {
  const documented = new Set(DESCRIBED_IN_WORDS);
  const updated = markdown.replace(BLOCK, (_, start, name, end) => {
    const node = schema.$defs[name];
    assert.ok(node, `the schema does not define ${name}`);
    for (const documentedName of [name, ...(memberDefinitions(node) ?? [])]) documented.add(documentedName);
    return [start, node.description, '', tableOf(schema, name), '', end].join('\n');
  });
  for (const [name, node] of Object.entries(schema.$defs))
    assert.ok(!node.properties || documented.has(name), `docs/PROTOCOL.md needs <!-- schema:${name} -->`);
  return updated;
}

function tableOf(schema, name) {
  const node = schema.$defs[name];
  const { typeOf, fieldsOf } = describer(schema);
  if (name === 'Methods') return methodTable(node, (value) => lines(fieldsOf(value)) || code(typeOf(value)));
  const members = memberDefinitions(node);
  if (members) return unionTable(schema, members, fieldsOf);
  const rows = fieldsOf(node).map(({ field, type, text }) => [field, type, text]);
  return table(['Field', 'Type', 'Description'], rows);
}

/** Names of the objects that a definition like `Event` chooses from. */
function memberDefinitions(node) {
  const names = node.oneOf?.map(definitionName);
  return names?.every(Boolean) ? names : undefined;
}

function unionTable(schema, names, fieldsOf) {
  const rows = names.map((name) => {
    const node = schema.$defs[name];
    const fields = fieldsOf(node).filter(({ field }) => field !== '`type`');
    return [code(node.properties.type?.const ?? name), node.description, lines(fields)];
  });
  return table(['Name', 'Meaning', 'Fields'], rows);
}

function methodTable(node, describe) {
  const rows = Object.entries(node.properties).map(([method, { description, properties }]) => [
    code(method),
    description,
    describe(properties.params),
    properties.result ? describe(properties.result) : 'Events',
  ]);
  return table(['Method', 'Meaning', 'Parameters', 'Result'], rows);
}

const lines = (fields) => fields.map(({ field, type, text }) => `${field} ${type}${text && `: ${text}`}`).join('<br>');

function describer(schema) {
  const isNamed = (name) => Boolean(schema.$defs[name].properties ?? memberDefinitions(schema.$defs[name]));
  const typeOf = createNotation(schema, {
    integer: 'integer',
    any: 'any',
    map: (value) => (value === 'any' ? 'object' : `object of ${value}`),
    isNamed,
  });
  /** Lists the fields of an object, each followed by those of an anonymous object in it. */
  const fieldsOf = (node, prefix = '') =>
    Object.entries(node.properties ?? {}).flatMap(([name, member]) => {
      const nested = fieldsOf(member, `${prefix}${name}.`);
      const definition = definitionName(member);
      // The description of a named type stands above its own table.
      const described = definition && isNamed(definition) ? member : resolve(schema, member);
      return [
        {
          field: code(`${prefix}${memberName(node, name)}`),
          type: code(nested.length ? 'object' : typeOf(member)),
          text: explanation(described),
        },
        ...nested,
      ];
    });
  return { typeOf, fieldsOf };
}

function explanation({ description = '', default: initial, ...node }) {
  const sentences = [description];
  for (const [keyword, state] of Object.entries(LIMITS))
    if (keyword in node && !description.includes(String(node[keyword]))) sentences.push(state(node[keyword]));
  if (initial !== undefined && !description.includes('Defaults to'))
    sentences.push(`Default \`${JSON.stringify(initial)}\`.`);
  return sentences.filter(Boolean).join(' ');
}

const code = (text) => `\`${text}\``;
const row = (cells) => `| ${cells.map((cell) => cell.replaceAll('|', '\\|')).join(' | ')} |`;
const table = (titles, rows) => [titles, titles.map(() => '---'), ...rows].map(row).join('\n');
