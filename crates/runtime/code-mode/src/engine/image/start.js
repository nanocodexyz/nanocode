const emptyTools = Object.freeze([]);
let recordBytes, sync, root, files;
if (globalThis.__zembedBind) {
  const { parse, stringify } = JSON;
  globalThis.__zembedBind = callback => {
    delete globalThis.__zembedBind;
    sync = callback;
    bindOutput();
  };
  const request = (op, input) => {
    const data = sync(stringify([op, input]));
    if (!data) throw new Error('Host operation denied');
    return parse(data);
  };
  const draw = length => request('bytes', length);
  const exchange = input => {
    const reply = request('tool', ['nanocode', 'bytes', input]);
    if (!('value' in reply)) throw new Error('Host operation denied');
    return reply.value;
  };
  const chunk = ((1 << 20) - 64) / 4 * 3;
  const index = (n, fallback = 0) => typeof n !== 'number' ? fallback : n > 0 ? Math.trunc(n) : 0;
  const view = (buffer, offset, length) => {
    if (!(buffer instanceof ArrayBuffer)) throw new TypeError('expected an ArrayBuffer');
    const start = index(offset);
    const size = index(length, buffer.byteLength - start);
    if (start > buffer.byteLength || size > buffer.byteLength - start) {
      throw new RangeError('byte range is outside the ArrayBuffer');
    }
    return new Uint8Array(buffer, start, size);
  };
  const source = (value, offset, length) => {
    if (typeof value === 'string') return new TextEncoder().encode(value);
    if (!(value instanceof ArrayBuffer)) throw new TypeError('expected a string or an ArrayBuffer');
    return view(value, offset, length);
  };
  const decode = (bytes, fatal) => {
    try {
      return new TextDecoder('utf-8', { fatal: fatal === true, ignoreBOM: true }).decode(bytes);
    } catch (error) {
      if (fatal !== true || !(error instanceof TypeError)) throw error;
      throw new TypeError('The encoded data was not valid utf-8');
    }
  };
  let file = 0;
  const reads = new Set(['read', 'list', 'stat', 'lstat', 'readlink', 'realpath', 'exists', 'access']);
  const unknown = 'This workspace call was running when its cell stopped; its outcome is unknown. '
    + 'Do not assume it did not run or automatically repeat it.';
  const live = input => {
    if (!reads.has(input?.op)) sync(stringify(['tool', ['nanocode', 'journal', null]]));
    const data = sync(stringify(['fs', input])) || '';
    return [data, !!data];
  };
  const recordFile = input => {
    emit('Q' + stringify(input));
    const [data, ok] = file < files.length ? files[file++] ?? [unknown, false] : live(input);
    emit('W' + stringify({ data, ok }));
    if (!ok) throw new Error(data || 'Host operation denied');
    return parse(data);
  };
  const take = value => {
    const id = typeof value === 'number' ? value : 0;
    const size = exchange('take:' + index(id));
    if (!size) throw new ReferenceError(`byte buffer ${id} is gone`);
    const bytes = new Uint8Array(Number(size));
    for (let i = 0; i < bytes.length; i += chunk) {
      const part = exchange('read:' + Math.min(chunk, bytes.length - i));
      bytes.set(Uint8Array.fromBase64(part), i);
    }
    return bytes;
  };
  globalThis.__nanocodeBytes = {
    put(value, offset, length) {
      const bytes = source(value, offset, length);
      exchange('begin:');
      let i = 0;
      for (; i + chunk < bytes.length; i += chunk) {
        exchange('chunk:' + bytes.subarray(i, i + chunk).toBase64());
      }
      return Number(exchange('put:' + bytes.subarray(i).toBase64()));
    },
    take: id => take(id).buffer,
    text: (id, fatal) => decode(take(id), fatal),
    discard(id) { exchange('discard:' + index(id)); },
    decode: (buffer, offset, length, fatal) => decode(view(buffer, offset, length), fatal),
    encode: value => source(value).slice().buffer,
    toBase64: (buffer, offset, length) => view(buffer, offset, length).toBase64(),
    fromBase64(value) {
      if (typeof value !== 'string') throw new TypeError('argument 0 must be a string');
      const clean = value.replace(/-/g, '+').replace(/_/g, '/').replace(/[^A-Za-z0-9+/]/g, '');
      return Uint8Array.fromBase64(clean.length % 4 === 1 ? clean.slice(0, -1) : clean).buffer;
    },
    digest(name, buffer, offset, length) {
      const bytes = view(buffer, offset, length);
      if (typeof name !== 'string') throw new TypeError('argument 0 must be a string');
      if (!['SHA-1', 'SHA-256', 'SHA-384', 'SHA-512'].includes(name)) {
        throw new TypeError(`unsupported digest ${name}`);
      }
      const hash = require('node:crypto').createHash(name);
      return new Uint8Array(hash.update(bytes).digest()).buffer;
    },
    random: length => new Uint8Array(globalThis.__zembedHost('bytes', index(length))).buffer,
  };
  Object.defineProperty(globalThis, '__zembedHost', { value(op, input) {
    if (op === 'bytes') return recordBytes ? recordBytes(input, draw) : draw(input);
    if (root && op === 'info') return { cwd: root, connected: true, append: true };
    if (root && op === 'fs') return files ? recordFile(input) : request(op, input);
    const workspace = globalThis.__nanocodeNodeWorkspace;
    if (op === 'info') {
      if (typeof workspace !== 'function') return {};
      return { ...workspace({ op }), connected: true };
    }
    if (op === 'fs' && typeof workspace === 'function') return workspace(input) ?? {};
    throw new Error('Host operation denied');
  }});
  const localFetch = globalThis.fetch;
  const LocalRequest = globalThis.Request;
  const startsWith = Function.call.bind(String.prototype.startsWith);
  const checkedFetch = async (input, init) => {
    const request = new LocalRequest(input, init);
    if (request.signal.aborted) throw request.signal.reason;
    if (startsWith(request.url, 'https:')) {
      const error = new TypeError('fetch failed');
      error.cause = new Error('Code Mode cells have no network access, so https: URLs cannot be fetched; use a tool instead');
      throw error;
    }
    return localFetch(request);
  };
  globalThis.fetch = (input, init) => {
    if (typeof input === 'string' && (startsWith(input, 'data:') || startsWith(input, 'blob:'))) {
      return localFetch(input, init);
    }
    return checkedFetch(input, init);
  };
}

const clock = globalThis.performance;
globalThis.performance = { now: () => clock.now() };
const helpers = install(globalThis);

function bindOutput() {
  emit = globalThis.text;
  Object.assign(globalThis, helpers.globals);
}

globalThis.__nanocodeStart = function (prelude) {
  delete globalThis.__nanocodeStart;
  if (!sync) bindOutput();
  const context = globalThis.ALL_TOOLS;
  const { tools, numbers } = context;
  root = context.root;
  definitions = tools;
  const visible = tools.length ? [] : emptyTools;
  for (let i = 0; i < tools.length; i++) {
    const tool = tools[i];
    visible[i] = Object.freeze({ name: tool.name, description: tool.description ?? null });
  }
  globalThis.ALL_TOOLS = tools.length ? Object.freeze(visible) : emptyTools;
  if (numbers) {
    const bytes = context.bytes;
    files = context.files;
    journal(numbers, emit, Date, Math.random, clock, context.base);
    let next = 0;
    recordBytes = (length, live) => {
      const data = next < bytes.length ? bytes[next++] : live(length);
      if (data.length !== length) throw new Error('Random byte replay length mismatch');
      emit('B' + JSON.stringify(data));
      return data;
    };
  }
  if (prelude) {
    const host = globalThis.__zembedHost;
    const callSync = (name, input) => {
      if (name !== 'ws' || !root) throw new TypeError('Synchronous host tool unavailable');
      return host(input.op === 'info' ? 'info' : 'fs', input);
    };
    const call = async (name, input) => name === 'ws'
      ? callSync(name, input) : globalThis.tools[name](input);
    Object.assign(globalThis, prelude(globalThis.tools, call, callSync) ?? {});
  }
  return helpers.images;
};
