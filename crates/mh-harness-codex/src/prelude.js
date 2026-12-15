// minimal-harness-codex code mode: the globals codex installs in every cell (code-mode-runtime
// globals.rs, callbacks.rs, value.rs, timers.rs), on QuickJS. Every helper error is thrown as a
// string, like codex's throw_type_error. The host is `__host(op, a, b)` (see code_mode.rs).
(() => {
  const H = __host;
  delete globalThis.__host;
  const G = globalThis;
  const def = (k, v) => Object.defineProperty(G, k, { value: v, writable: true, configurable: true, enumerable: false });
  const EXIT = {};
  let exited = false;

  // QuickJS stacks are frames only ("    at f (exec_main.mjs:1:21)"); show them like V8.
  const v8stack = (e, st) => {
    let head;
    try { head = String(e); } catch (_) { head = 'Error'; }
    // QuickJS: "'x' is not defined"; V8: "x is not defined"
    head = head.replace(/^ReferenceError: '([^']*)' is not defined$/, 'ReferenceError: $1 is not defined');
    if (e instanceof SyntaxError) return head;
    const frames = st.split('\n')
      .filter((l) => l.startsWith('    at ') && !l.includes('prelude.js') && !l.endsWith('(native)'))
      .map((l) => l.replace(/^    at (?:<eval>|<anonymous>) \((.*)\)$/, '    at $1'));
    return frames.length ? head + '\n' + frames.join('\n') : head;
  };
  // value_to_error_text
  const errText = (e) => {
    if (e !== null && (typeof e === 'object' || typeof e === 'function')) {
      let st;
      try { st = e.stack; } catch (_) {}
      if (typeof st === 'string') return st === '' || st.startsWith('    at ') ? v8stack(e, st) : st;
    }
    if (exited) return '';
    try { return String(e); } catch (_) { return ''; }
  };
  // serialize_output_text
  const str = (v) => {
    const t = typeof v;
    if (v === undefined || v === null || t === 'boolean' || t === 'number' || t === 'bigint' || t === 'string') return String(v);
    let j;
    try { j = JSON.stringify(v); } catch (e) { throw errText(e); }
    if (j !== undefined) return j;
    try { return String(v); } catch (_) { return ''; }
  };
  const key = (k, what) => {
    try { return `${k}`; } catch (_) { throw `${what} key must be a string`; }
  };

  // nested tools: `tools[name](args)` -> a promise settled by `__settle(id, "1"+json | "0"+error)`
  const pending = new Map();
  def('__settle', (id, s) => {
    const p = pending.get(id);
    if (!p) return;
    pending.delete(id);
    if (s[0] === '1') p[0](JSON.parse(s.slice(1)));
    else p[1](s.slice(1));
  });
  const call = (name, kind, a, shown) => {
    let payload;
    if (kind === 'c') {
      if (typeof a !== 'string') return Promise.reject(`tool \`${shown}\` expects a string input`);
      payload = a;
    } else {
      let j;
      if (a !== undefined) {
        try { j = JSON.stringify(a); } catch (e) { return Promise.reject(errText(e)); }
      }
      if (j === undefined) payload = '{}';
      else if (j[0] !== '{') return Promise.reject(`tool \`${shown}\` expects a JSON object for arguments`);
      else payload = j;
    }
    return new Promise((res, rej) => {
      pending.set(H(2, name, payload), [res, rej]);
    });
  };
  const tools = {};
  const all = [];
  for (const [name, kind, description, shown] of JSON.parse(H(20))) {
    tools[name] = (a) => call(name, kind, a, shown);
    all.push({ name, description });
  }
  def('tools', tools);
  def('ALL_TOOLS', all);

  def('text', (v) => { H(0, str(v)); });
  def('notify', (v) => {
    const s = str(v);
    if (s.trim() === '') throw 'notify expects non-empty text';
    H(1, s);
  });
  def('store', (k, v) => {
    const name = key(k, 'store');
    let j;
    if (v !== undefined) {
      try { j = JSON.stringify(v); } catch (e) { throw errText(e); }
    }
    if (j === undefined) throw `Unable to store ${JSON.stringify(name)}. Only plain serializable objects can be stored.`;
    H(3, name, j);
  });
  def('load', (k) => {
    const r = H(4, key(k, 'load'));
    return r === undefined ? undefined : JSON.parse(r);
  });
  def('exit', () => {
    H(8);
    exited = true;
    throw EXIT;
  });
  def('yield_control', () => { H(7); });

  const timers = new Map();
  def('setTimeout', (cb, ms) => {
    if (typeof cb !== 'function') throw 'setTimeout expects a function callback';
    let d = Number(ms);
    d = Number.isFinite(d) && d > 0 ? Math.trunc(d) : 0;
    const id = H(5, String(d));
    timers.set(id, cb);
    return id;
  });
  def('clearTimeout', (id) => {
    if (id === undefined || id === null) return;
    let n;
    try { n = Number(id); } catch (_) { throw 'clearTimeout expects a numeric timeout id'; }
    if (!Number.isFinite(n) || n <= 0) return;
    if (timers.delete(n)) H(6, String(n));
  });
  def('__timer', (id) => {
    const cb = timers.get(id);
    if (!cb) return;
    timers.delete(id);
    try { cb.call(undefined); } catch (e) { if (e !== EXIT && !exited) H(10, errText(e)); }
  });
  def('__fail', (e) => {
    if (e === EXIT || exited) return;
    H(10, errText(e));
  });

  // images
  const DETAILS = ['auto', 'low', 'high', 'original'];
  const dataUrl = (url) => {
    if (/^https?:/i.test(url)) throw 'Tool call failed: remote image URLs are not supported in tool outputs. Pass a base64 data URI instead';
    if (!/^data:/i.test(url)) throw 'Tool call failed: invalid image output. Pass a base64 data URI instead';
    return url;
  };
  const detailOf = (d) => {
    if (d === undefined || d === null) return 'high';
    const l = String(d).toLowerCase();
    if (!DETAILS.includes(l)) throw 'image detail must be one of: auto, low, high, original';
    return l;
  };
  const image = (x, detail) => {
    let url;
    let d = detail;
    if (typeof x === 'string') url = x;
    else if (x !== null && typeof x === 'object') {
      if (typeof x.image_url === 'string') {
        url = x.image_url;
        if (d === undefined) d = x.detail;
      } else if (x.type === 'image' && typeof x.data === 'string') url = `data:${x.mimeType};base64,${x.data}`;
    }
    if (url === undefined) throw 'image expects a data URL string, { image_url }, or an MCP ImageContent block';
    H(9, dataUrl(url), detailOf(d));
  };
  def('image', image);
  def('generatedImage', (r) => {
    if (r === null || typeof r !== 'object' || typeof r.image_url !== 'string') throw 'generatedImage expects { image_url, output_hint? }';
    H(9, dataUrl(r.image_url), 'high');
    if (typeof r.output_hint === 'string') H(0, r.output_hint);
  });
  def('audio', () => { throw 'audio output is not supported by minimal-harness-codex'; });
  const one = (b) => {
    if (b !== null && typeof b === 'object' && b.type === 'text' && typeof b.text === 'string') return H(0, b.text);
    if (b !== null && typeof b === 'object' && b.type === 'image') return image(b);
    throw 'content expects one MCP ContentBlock';
  };
  def('content', (b) => {
    if (b !== null && typeof b === 'object' && typeof b.type !== 'string' && typeof b[Symbol.iterator] === 'function') {
      for (const x of b) one(x);
      return;
    }
    one(b);
  });
})();
