// Exercise the actual wasm-bindgen JavaScript boundary, including values that cannot be
// constructed in native Rust tests. Build using the project's pinned Rust toolchain:
//
// cargo build --locked --lib --no-default-features --features wasm \
//   --target wasm32-unknown-unknown
// wasm-bindgen --target nodejs --out-dir target/wasm-node \
//   target/wasm32-unknown-unknown/debug/toon.wasm
// node --test tests/wasm_bindings.cjs
//
// The wasm-bindgen CLI version must match Cargo.lock. TOON_WASM_BINDINGS can override
// the generated module path when the Cargo target directory is elsewhere.

const assert = require('node:assert/strict');
const path = require('node:path');
const test = require('node:test');

const bindingsPath = process.env.TOON_WASM_BINDINGS
  ? path.resolve(process.env.TOON_WASM_BINDINGS)
  : path.resolve(__dirname, '../target/wasm-node/toon.js');
const toon = require(bindingsPath);

function throwsOptionError(operation, name) {
  assert.throws(operation, (error) => {
    assert.ok(error instanceof Error, 'options must throw a JavaScript Error');
    assert.ok(!(error instanceof WebAssembly.RuntimeError), 'options must not trap WASM');
    assert.match(error.message, new RegExp(name));
    return true;
  });
}

test('exports a usable WebAssembly codec', () => {
  const value = { users: [{ id: 1, name: 'Alice' }, { id: 2, name: 'Bob' }] };
  const encoded = toon.encode(JSON.stringify(value));
  assert.equal(encoded, 'users[2]{id,name}:\n  1,Alice\n  2,Bob');
  assert.deepEqual(JSON.parse(toon.decode(encoded)), value);
  assert.deepEqual(JSON.parse(toon.decode_pretty(encoded)), value);
  assert.match(toon.version(), /^\d+\.\d+\.\d+/);
});

test('applies valid encoder and decoder options', () => {
  assert.equal(
    toon.encode_with_options('{"a":{"b":{"c":1}}}', { keyFolding: 'safe', flattenDepth: 2, indent: 4 }),
    'a.b:\n    c: 1',
  );
  assert.equal(toon.encode_with_options('[1,2]', { delimiter: '|' }), '[2|]: 1|2');
  assert.equal(toon.encode_with_options('[1,2]', { delimiter: '\t' }), '[2\t]: 1\t2');
  assert.deepEqual(
    JSON.parse(toon.decode_with_options('a.b: 1', { expandPaths: 'safe' })),
    { a: { b: 1 } },
  );
  assert.deepEqual(
    JSON.parse(toon.decode_with_options('a:\n    b: 1', { indent: 4, strict: true })),
    { a: { b: 1 } },
  );
});

test('uses defaults only for omitted or undefined options', () => {
  const json = '{"a":{"b":1}}';
  const encoded = toon.encode(json);
  for (const options of [undefined, null, {}, { indent: undefined, delimiter: undefined, keyFolding: undefined, flattenDepth: undefined }]) {
    assert.equal(toon.encode_with_options(json, options), encoded);
  }
  for (const options of [undefined, null, {}, { indent: undefined, strict: undefined, expandPaths: undefined }]) {
    assert.deepEqual(JSON.parse(toon.decode_with_options(encoded, options)), JSON.parse(json));
  }
});

test('rejects non-object option containers', () => {
  for (const value of [false, 0, 2, 'safe', 2n, Symbol('options')]) {
    assert.throws(() => toon.encode_with_options('{}', value), /Options must be an object/);
    assert.throws(() => toon.decode_with_options('', value), /Options must be an object/);
  }
});

test('rejects lossy numeric coercions and values outside wasm32', () => {
  const invalid = [NaN, Infinity, -Infinity, -1, 0.5, 1.5, '2', null, true, 2n, {}, 2 ** 32, Number.MAX_SAFE_INTEGER + 1];
  for (const value of invalid) {
    throwsOptionError(() => toon.encode_with_options('{}', { indent: value }), 'indent');
    throwsOptionError(() => toon.encode_with_options('{}', { flattenDepth: value }), 'flattenDepth');
    throwsOptionError(() => toon.decode_with_options('', { indent: value }), 'indent');
  }
  // A representable limit is safe here: an empty object never allocates indentation.
  assert.equal(toon.encode_with_options('{}', { indent: 2 ** 32 - 1, flattenDepth: 2 ** 32 - 1 }), '');
  assert.deepEqual(JSON.parse(toon.decode_with_options('', { indent: 2 ** 32 - 1 })), {});
});

test('rejects zero encoding indentation without trapping', () => {
  for (const indent of [0, -0]) {
    throwsOptionError(() => toon.encode_with_options('{"a":{"b":1}}', { indent }), '[Ii]ndent');
  }
  assert.equal(toon.encode_with_options('{"a":{"b":1}}', { keyFolding: 'safe', flattenDepth: 0 }), 'a:\n  b: 1');
  assert.deepEqual(JSON.parse(toon.decode_with_options('a: 1', { indent: 0 })), { a: 1 });
});

test('requires exactly one supported delimiter', () => {
  for (const delimiter of ['', '||', ',extra', 'tab', '\\t', 'x', '\n', '🦀', null, true, 1, {}, Symbol('delimiter')]) {
    throwsOptionError(() => toon.encode_with_options('[1,2]', { delimiter }), 'delimiter');
  }
});

test('rejects unknown folding and expansion modes', () => {
  for (const value of ['SAFE', '', 'unsupported', null, true, 1, {}, []]) {
    throwsOptionError(() => toon.encode_with_options('{}', { keyFolding: value }), 'keyFolding');
    throwsOptionError(() => toon.decode_with_options('', { expandPaths: value }), 'expandPaths');
  }
});

test('requires a real boolean for strict decoding', () => {
  for (const strict of [null, 0, 1, 'false', {}, []]) {
    throwsOptionError(() => toon.decode_with_options('[2]: 1', { strict }), 'strict');
  }
  assert.deepEqual(JSON.parse(toon.decode_with_options('[2]: 1', { strict: false })), [1]);
  assert.throws(() => toon.decode_with_options('[2]: 1', { strict: true }), /Decode error/);
});

test('propagates getters and proxy failures instead of using defaults', () => {
  for (const name of ['indent', 'delimiter', 'keyFolding', 'flattenDepth']) {
    const options = Object.defineProperty({}, name, { get() { throw new Error(`getter-${name}`); } });
    throwsOptionError(() => toon.encode_with_options('{}', options), name);
  }
  for (const name of ['indent', 'strict', 'expandPaths']) {
    const options = Object.defineProperty({}, name, { get() { throw new Error(`getter-${name}`); } });
    throwsOptionError(() => toon.decode_with_options('', options), name);
  }
  const options = new Proxy({}, { get() { throw new Error('proxy failure'); } });
  assert.throws(() => toon.encode_with_options('{}', options), /Failed to read option/);
  assert.throws(() => toon.decode_with_options('', options), /Failed to read option/);
});

test('reports malformed input through the JavaScript error boundary', () => {
  assert.throws(() => toon.encode('{'), /Invalid JSON/);
  assert.throws(() => toon.decode('[2]: 1'), /Decode error/);
});

test('decodes numbers to the same exact JSON text as JavaScript', () => {
  const values = [
    0, -0, 1, -2, 1.5,
    1e-7, 1e-6, 1.0000000000000002e-6,
    1e20, 1e21, 1.5e21,
    18446744073709551615,
    Number.MIN_VALUE, Number.MAX_VALUE,
    8404127852096713 / 4,
  ];
  const expected = JSON.stringify(values);
  const encoded = toon.encode(expected);
  assert.equal(toon.decode(encoded), expected);
  assert.equal(toon.decode_with_options(encoded, { strict: true }), expected);
  assert.equal(toon.decode_pretty(encoded), JSON.stringify(values, null, 2));
  assert.equal(toon.decode('-0'), '0');
  assert.equal(toon.decode('42'), '42');
});

test('normalizes overflowing JSON numbers through both encoding exports', () => {
  const sources = [
    '1e400',
    '-1e400',
    '[0e400,1e-400,1.7976931348623158e308,1.7976931348623159e308]',
    '{"text":"1e400","$serde_json::private::Number":"1e400","value":1e400}',
    `[1e${'9'.repeat(512)}]`,
  ];
  for (const source of sources) {
    const expected = JSON.stringify(JSON.parse(source));
    assert.equal(toon.decode(toon.encode(source)), expected);
    assert.equal(
      toon.decode_with_options(
        toon.encode_with_options(source, { delimiter: '|', indent: 4 }),
        { indent: 4 },
      ),
      expected,
    );
  }
  for (const source of ['01e400', '+1e400', '1e400.0', '[1e400,]', 'NaN']) {
    assert.throws(() => toon.encode(source), /Invalid JSON/);
    assert.throws(() => toon.encode_with_options(source, {}), /Invalid JSON/);
  }
});

test('escapes every control character while preserving Unicode and solidus', () => {
  const controls = String.fromCharCode(...Array.from({ length: 32 }, (_, value) => value));
  const text = controls + '"\\/\u007f\u0085\u2028\u2029\ufeffé😀';
  const escapedKey = 'key:' + text;
  const value = { [escapedKey]: text, after: 'plain' };
  const expected = JSON.stringify(value);
  const encoded = toon.encode(expected);
  assert.equal(toon.decode(encoded), expected);
  assert.equal(toon.decode_with_options(encoded, {}), expected);
  assert.equal(toon.decode_pretty(encoded), JSON.stringify(value, null, 2));
});

test('preserves source object order and safe-expansion quotation in JSON text', () => {
  // Integer-looking object keys must keep their TOON order; JSON.parse would hide this.
  const input = '"10": ten\n"2": two\nlast: true\nfirst: null';
  const expected = '{"10":"ten","2":"two","last":true,"first":null}';
  assert.equal(toon.decode(input), expected);
  assert.equal(toon.decode_with_options(input, { strict: true }), expected);
  assert.equal(
    toon.decode_pretty(input),
    '{\n  "10": "ten",\n  "2": "two",\n  "last": true,\n  "first": null\n}',
  );
  assert.equal(
    toon.decode_with_options(
      'tail: 1\nitem.value: 2\n"item.value": literal\nlast[0]:',
      { expandPaths: 'safe' },
    ),
    '{"tail":1,"item":{"value":2},"item.value":"literal","last":[]}',
  );
});

test('pretty JSON uses two spaces, compact empty containers and no final newline', () => {
  const value = {
    items: [{}, [], { lines: 'line\nquote"', active: true }, [null, 1]],
    empty: [],
    last: {},
  };
  const encoded = toon.encode(JSON.stringify(value));
  const pretty = toon.decode_pretty(encoded);
  assert.equal(pretty, JSON.stringify(value, null, 2));
  assert.equal(pretty.endsWith('\n'), false);
  for (const empty of [{}, []]) {
    assert.equal(toon.decode_pretty(toon.encode(JSON.stringify(empty))), JSON.stringify(empty));
  }
});
