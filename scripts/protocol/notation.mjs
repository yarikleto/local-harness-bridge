/** What the schema says about a value without changing its type. The Rust tests check these keywords. */
const CONSTRAINTS = new Set(
  'description default examples pattern minLength maxLength minimum maximum minItems maxItems propertyNames not'.split(
    ' ',
  ),
);
const TYPES = new Set('$ref type const enum anyOf oneOf items properties required additionalProperties'.split(' '));

/** Follows a reference and keeps what is said next to it. */
export function resolve(schema, node) {
  if (!node.$ref) return node;
  const path = node.$ref.replace('#/', '').split('/');
  const { $ref, ...beside } = node;
  return {
    ...resolve(
      schema,
      path.reduce((target, name) => target[name], schema),
    ),
    ...beside,
  };
}

/** The name under `$defs` that a reference points to, unless it points deeper. */
export const definitionName = (node) => /^#\/\$defs\/(\w+)$/.exec(node.$ref ?? '')?.[1];

/**
 * Writes types in TypeScript's notation. `words` names what the languages of the readers call differently:
 * `integer`, `any`, and `map(type)`. `isNamed(definition)` tells which definitions they know by name.
 */
export function createNotation(schema, words) {
  const typeOf = (node) => {
    for (const keyword of Object.keys(node))
      if (!TYPES.has(keyword) && !CONSTRAINTS.has(keyword)) throw new Error(`unknown schema keyword ${keyword}`);
    const name = definitionName(node);
    if (name && words.isNamed(name)) return name;
    if (node.$ref) return typeOf(resolve(schema, node));
    if ('const' in node) return JSON.stringify(node.const);
    if (node.enum) return union(node.enum.map((value) => JSON.stringify(value)));
    if (Array.isArray(node.type)) return union(node.type.map((type) => typeOf({ ...node, type })));
    // Next to a type, `anyOf` and `oneOf` only constrain the value.
    if (!node.type) return union(alternatives(node).map(typeOf));
    if (node.type === 'object') return node.properties ? members(node) : words.map(mapValue(node));
    if (node.type === 'array') return listOf(typeOf(node.items));
    return node.type === 'integer' ? words.integer : node.type;
  };
  const mapValue = ({ additionalProperties: value }) => (typeof value === 'object' ? typeOf(value) : words.any);
  const members = (node) =>
    `{ ${Object.entries(node.properties)
      .map(([name, member]) => `${memberName(node, name)}: ${typeOf(member)}`)
      .join('; ')} }`;
  const union = (types) => (types.length ? types.join(' | ') : words.any);
  return typeOf;
}

/** A member's name, marked when it may be absent. */
export function memberName(object, name) {
  const quoted = /^\w+$/.test(name) ? name : JSON.stringify(name);
  return object.required?.includes(name) ? quoted : `${quoted}?`;
}

const listOf = (type) => (type.includes(' ') ? `(${type})[]` : `${type}[]`);

/** An enumeration that later cores may extend also allows any string; only its known values are written. */
function alternatives({ anyOf = [], oneOf = [] }) {
  const all = [...anyOf, ...oneOf];
  return all.some((node) => node.enum) ? all.filter((node) => node.type !== 'string') : all;
}
