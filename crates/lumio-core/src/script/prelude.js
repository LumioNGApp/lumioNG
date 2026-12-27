// prelude.js — mongosh read shim for QuickJS
// Injected globals from Rust host:
//   __find, __aggregate, __count, __distinct, __runCommand, __adminCommand, __listCollections
//   __cursorFetch, __cursorClose, __print, __loadSnippet
//   __DBNAME  (current database name string)
//
// All host fns accept/return Canonical Extended JSON strings.
// __find / __aggregate return: {"handle":<u32>,"rows":[<doc>,...],"exhausted":<bool>,"bytes":<u32>}
// __cursorFetch returns:       {"rows":[<doc>,...],"exhausted":<bool>,"bytes":<u32>}
// __count returns:             {"$numberLong":"<n>"}
// __distinct returns:          [<value>, ...]
//
// "bytes" is the size in bytes of the batch's row JSON, reported by the host so Cursor.toArray()
// can stop pulling more once the accumulated result gets too large — a handful of huge documents
// (e.g. 10 docs x 16MB) would otherwise exhaust the QuickJS heap long before __CAP (a row count)
// ever kicks in.

"use strict";

// Total accumulated row-JSON bytes toArray() will pull before stopping (0 = unlimited). Not
// user-configurable — like the engine's 256MB heap limit, it's an internal safety valve.
var __BYTE_CAP = 48 * 1024 * 1024;

// ── BSON constructors ─────────────────────────────────────────────────────────
// Each returns a plain object with toJSON() that emits Canonical Extended JSON,
// which __stringify sends to the host.

function ObjectId(hex) {
  if (hex === undefined) {
    // Generate a random 24-hex string as a placeholder (not real OID generation)
    hex = Array.from({ length: 24 }, () => Math.floor(Math.random() * 16).toString(16)).join("");
  }
  const o = Object.create(ObjectId.prototype);
  o.$oid = hex && hex.$oid ? hex.$oid : hex;
  return o;
}
ObjectId.prototype.toJSON = function () { return { $oid: this.$oid }; };
ObjectId.prototype.toString = function () { return this.$oid; };
ObjectId.prototype.toHexString = ObjectId.prototype.toString;
ObjectId.prototype.equals = function (other) { return !!other && other.$oid === this.$oid; };

function NumberInt(v) {
  const o = Object.create(NumberInt.prototype);
  o.$numberInt = String(Math.trunc(Number(v)));
  return o;
}
NumberInt.prototype.toJSON = function () { return { $numberInt: this.$numberInt }; };
NumberInt.prototype.valueOf = function () { return parseInt(this.$numberInt, 10); };
NumberInt.prototype.toString = function () { return this.$numberInt; };
NumberInt.prototype.toNumber = NumberInt.prototype.valueOf;

function NumberLong(v) {
  const o = Object.create(NumberLong.prototype);
  o.$numberLong = v && v.$numberLong !== undefined ? v.$numberLong : String(v);
  return o;
}
NumberLong.prototype.toJSON = function () { return { $numberLong: this.$numberLong }; };
NumberLong.prototype.valueOf = function () { return Number(this.$numberLong); };
NumberLong.prototype.toString = function () { return this.$numberLong; };
NumberLong.prototype.toNumber = NumberLong.prototype.valueOf;

function NumberDecimal(v) {
  const o = Object.create(NumberDecimal.prototype);
  o.$numberDecimal = v && v.$numberDecimal !== undefined ? v.$numberDecimal : String(v);
  return o;
}
NumberDecimal.prototype.toJSON = function () { return { $numberDecimal: this.$numberDecimal }; };
NumberDecimal.prototype.valueOf = function () { return Number(this.$numberDecimal); };
NumberDecimal.prototype.toString = function () { return this.$numberDecimal; };
NumberDecimal.prototype.toNumber = NumberDecimal.prototype.valueOf;

// A real Date, as in mongosh; __stringify sends it as { "$date": { "$numberLong": "<epoch_ms>" } }.
// A time without a zone is UTC, as in mongosh (JS reads it as local time).
function ISODate(s) {
  if (typeof s === "string") {
    s = s.trim().replace(/^(\d{4}-\d\d-\d\d) +(?=\d)/, "$1T");
    if (/^\d{4}-\d\d-\d\dT[\d:.]+$/.test(s)) s += "Z";
  }
  const d = s ? new Date(s) : new Date();
  if (isNaN(d.getTime())) throw new Error("ISODate(): invalid date " + s);
  return d;
}

// ── Values crossing the host boundary ─────────────────────────────────────────
// Every value sent to or read from the host goes through __stringify / __parse, never plain JSON:
// JSON.stringify drops undefined (widening a filter) and turns Date, RegExp and NaN into other values.

// Integral doubles read as plain numbers; their raw form is kept here per parent, so writing an
// untouched field back does not turn a double into an int.
var __rawDoubles = new WeakMap();

function __scalar(key, v) {
  switch (key) {
    case "$numberInt": return Number(v.$numberInt);
    case "$numberDouble": return Number(v.$numberDouble);
    case "$numberLong": return NumberLong(v);
    case "$numberDecimal": return NumberDecimal(v);
    case "$oid": return ObjectId(v.$oid);
    case "$date": {
      const raw = v.$date;
      const d = new Date(raw && raw.$numberLong !== undefined ? Number(raw.$numberLong) : raw);
      return isNaN(d.getTime()) ? v : d; // beyond JS's date range: keep the raw value
    }
    default: return v;
  }
}

function __revive(v) {
  if (v === null || typeof v !== "object") return v;
  const keys = Object.keys(v);
  if (keys.length === 1 && keys[0].charAt(0) === "$" && !Array.isArray(v)) {
    const s = __scalar(keys[0], v);
    if (s !== v) return s;
  }
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i];
    const x = v[k];
    if (x === null || typeof x !== "object" || k === "__proto__") continue;
    const r = __revive(x);
    if (r === x) continue;
    v[k] = r;
    if (x.$numberDouble !== undefined && Number.isInteger(r)) {
      let raws = __rawDoubles.get(v);
      if (!raws) { raws = new Map(); __rawDoubles.set(v, raws); }
      raws.set(k, { value: r, text: x.$numberDouble });
    }
  }
  return v;
}

function __parse(text) { return __revive(JSON.parse(text)); }

// Canonical ExtJSON text of a script value. Functions throw, unless `lenient` (display only).
function __stringify(v, lenient) { return __ser(v, !!lenient, 0); }

function __ser(v, lenient, depth) {
  if (v === undefined || v === null) return "null";
  switch (typeof v) {
    case "string": return JSON.stringify(v);
    case "boolean": return String(v);
    case "bigint": return '{"$numberLong":"' + v + '"}';
    case "number":
      if (!isFinite(v)) return '{"$numberDouble":"' + v + '"}';
      return Object.is(v, -0) ? '{"$numberDouble":"-0.0"}' : String(v);
    case "function":
    case "symbol":
      if (lenient) return "null";
      throw new Error("A " + typeof v + " cannot be sent to MongoDB");
  }
  if (depth > 200) throw new Error("Value is circular or nested too deeply");
  if (v instanceof Date) {
    if (isNaN(v.getTime())) {
      if (lenient) return "null";
      throw new Error("Invalid Date cannot be sent to MongoDB");
    }
    return '{"$date":{"$numberLong":"' + v.getTime() + '"}}';
  }
  if (v instanceof RegExp) {
    const options = v.flags.replace(/[^imsu]/g, "");
    return '{"$regularExpression":{"pattern":' + JSON.stringify(v.source) + ',"options":"' + options + '"}}';
  }
  if (v instanceof Number || v instanceof String || v instanceof Boolean) return __ser(v.valueOf(), lenient, depth);
  if (typeof v.toJSON === "function") return __ser(v.toJSON(), lenient, depth + 1);
  const raws = __rawDoubles.get(v);
  const one = function (k) {
    const x = v[k];
    const raw = raws && raws.get(k);
    if (raw && Object.is(raw.value, x)) return '{"$numberDouble":' + JSON.stringify(raw.text) + "}";
    return __ser(x, lenient, depth + 1);
  };
  const parts = [];
  if (Array.isArray(v)) {
    for (let i = 0; i < v.length; i++) parts.push(one(String(i)));
    return "[" + parts.join(",") + "]";
  }
  const keys = Object.keys(v);
  for (let i = 0; i < keys.length; i++) {
    if (lenient && typeof v[keys[i]] === "function") continue;
    parts.push(JSON.stringify(keys[i]) + ":" + one(keys[i]));
  }
  return "{" + parts.join(",") + "}";
}

// Saved scripts written when documents were raw ExtJSON read `d.n.$numberInt` / `d.t.$date.$numberLong`.
["$numberInt", "$numberDouble"].forEach(function (k) {
  Object.defineProperty(Number.prototype, k, { get() { return String(this); } });
});
Object.defineProperty(Date.prototype, "$date", { get() { return { $numberLong: String(this.getTime()) }; } });

// Copy of an options object without its undefined entries (an option left undefined is not set).
function _clean(o) {
  const out = {};
  Object.keys(o || {}).forEach(function (k) { if (o[k] !== undefined) out[k] = o[k]; });
  return out;
}

// `opts` restricted to `allowed`; an option we would otherwise ignore silently throws instead.
function _pick(opts, allowed, method) {
  const out = _clean(opts);
  Object.keys(out).forEach(function (k) {
    if (allowed.indexOf(k) < 0) throw new Error(method + "(): option \"" + k + "\" is not supported in LumioNG");
  });
  return out;
}

// A write must name its target: a missing filter is almost always an undefined variable.
function _filter(filter, method) {
  if (filter === null || typeof filter !== "object" || Array.isArray(filter)) {
    throw new Error(method + "() needs a filter document; pass {} to match every document");
  }
  return filter;
}

function _cmd(dbn, cmd) { return __parse(__runCommand(dbn, __stringify(_clean(cmd)))); }
function _admin(cmd) { return __parse(__adminCommand(__stringify(_clean(cmd)))); }

// Every row of an opened host reply ({handle, rows, exhausted}).
function _rows(reply) {
  const out = __revive(reply.rows);
  let exhausted = reply.exhausted;
  while (!exhausted) {
    const b = JSON.parse(__cursorFetch(reply.handle, 1000));
    const rows = __revive(b.rows);
    for (let i = 0; i < rows.length; i++) out.push(rows[i]);
    exhausted = b.exhausted;
  }
  return out;
}

// Pure-JS base64 encoder (btoa is not available in QuickJS / rquickjs).
function _base64(bytes) {
  const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let out = "", i = 0;
  for (; i + 2 < bytes.length; i += 3) {
    const b = (bytes[i] << 16) | (bytes[i+1] << 8) | bytes[i+2];
    out += chars[(b >> 18) & 63] + chars[(b >> 12) & 63] + chars[(b >> 6) & 63] + chars[b & 63];
  }
  if (i + 1 === bytes.length) { const b = bytes[i] << 16; out += chars[(b >> 18) & 63] + chars[(b >> 12) & 63] + "=="; }
  else if (i + 2 === bytes.length) { const b = (bytes[i] << 16) | (bytes[i+1] << 8); out += chars[(b >> 18) & 63] + chars[(b >> 12) & 63] + chars[(b >> 6) & 63] + "="; }
  return out;
}

// Coerce an ExtJSON numeric wrapper ($numberLong/$numberInt/$numberDouble) or raw value
// into a JS number (for size/count helpers that read command replies).
function _num(v) {
  if (v && typeof v === "object") {
    if (v.$numberLong !== undefined) return Number(v.$numberLong);
    if (v.$numberInt !== undefined) return Number(v.$numberInt);
    if (v.$numberDouble !== undefined) return Number(v.$numberDouble);
    if (v.$numberDecimal !== undefined) return Number(v.$numberDecimal);
  }
  return Number(v);
}

// UUID: stored as $binary with subtype "04" (UUID subtype); a random v4 one without an argument.
function UUID(hex) {
  let bytes;
  if (hex === undefined) {
    bytes = Array.from({ length: 16 }, () => Math.floor(Math.random() * 256));
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
  } else {
    const clean = String(hex).replace(/-/g, "");
    if (!/^[0-9a-fA-F]{32}$/.test(clean)) throw new Error("UUID(): invalid UUID " + hex);
    bytes = clean.match(/../g).map((b) => parseInt(b, 16));
  }
  const text = bytes.map((b) => b.toString(16).padStart(2, "0")).join("").replace(/^(.{8})(.{4})(.{4})(.{4})/, "$1-$2-$3-$4-");
  const b64 = _base64(bytes);
  return {
    toJSON() { return { $binary: { base64: b64, subType: "04" } }; },
    toString() { return text; },
  };
}

// BinData(subtype, base64str)
function BinData(subtype, base64) {
  const subTypeHex = subtype.toString(16).padStart(2, "0");
  return {
    toJSON() { return { $binary: { base64: base64, subType: subTypeHex } }; },
    toString() { return "BinData(" + subtype + ", " + base64 + ")"; },
  };
}

// Timestamp: { "$timestamp": { "t": <seconds>, "i": <increment> } }
function Timestamp(t, i) {
  t = t || 0;
  i = i || 0;
  return {
    toJSON() { return { $timestamp: { t: t, i: i } }; },
    toString() { return "Timestamp(" + t + ", " + i + ")"; },
  };
}

function MinKey() {
  return {
    toJSON() { return { $minKey: 1 }; },
    toString() { return "MinKey()"; },
  };
}
function MaxKey() {
  return {
    toJSON() { return { $maxKey: 1 }; },
    toString() { return "MaxKey()"; },
  };
}

// ── Write helpers ─────────────────────────────────────────────────────────────

// Wrap a __write ack (ExtJSON string) into a mongosh-style result object.
function WriteResult(ackJson) {
  var a = __parse(ackJson);
  return {
    acknowledged: true,
    insertedId: (a.insertedIds && a.insertedIds[0]) || null,
    insertedCount: Number((a.insertedCount && a.insertedCount.$numberLong) || 0),
    matchedCount: Number((a.matchedCount && a.matchedCount.$numberLong) || 0),
    modifiedCount: Number((a.modifiedCount && a.modifiedCount.$numberLong) || 0),
    upsertedCount: Number((a.upsertedCount && a.upsertedCount.$numberLong) || 0),
    upsertedId: (a.upsertedIds && a.upsertedIds[0]) || null,
    deletedCount: Number((a.deletedCount && a.deletedCount.$numberLong) || 0),
    toJSON() { return a; },
  };
}
function BulkWriteResult(ackJson) { return WriteResult(ackJson); }

// Send one op array to the host and wrap the ack.
function _runWrite(dbn, c, ordered, ops) {
  var ack = __write(dbn, c, __stringify({ ordered: ordered, ops: ops }));
  return WriteResult(ack);
}

var _COMMON_WRITE_OPTS = ["collation", "hint", "let", "comment", "writeConcern"];
var _WRITE_OPTS = {
  insertOne: ["comment", "writeConcern", "bypassDocumentValidation"],
  insertMany: ["comment", "writeConcern", "bypassDocumentValidation"],
  updateOne: _COMMON_WRITE_OPTS.concat(["upsert", "arrayFilters", "bypassDocumentValidation", "sort"]),
  updateMany: _COMMON_WRITE_OPTS.concat(["upsert", "arrayFilters", "bypassDocumentValidation"]),
  replaceOne: _COMMON_WRITE_OPTS.concat(["upsert", "bypassDocumentValidation", "sort"]),
  deleteOne: _COMMON_WRITE_OPTS,
  deleteMany: _COMMON_WRITE_OPTS,
};

// One filtered write op; `fields` holds its update / replacement.
function _writeOp(op, filter, fields, opts) {
  return Object.assign({ op: op, filter: _filter(filter, op) }, fields, { options: _pick(opts, _WRITE_OPTS[op], op) });
}

// Options of a whole batch: its order, and the ones each op gets unless it has its own.
function _batch(opts, method, allowed) {
  const common = _pick(opts, ["ordered"].concat(allowed), method);
  const ordered = common.ordered !== false;
  delete common.ordered;
  return {
    ordered: ordered,
    apply(op) {
      const own = {};
      Object.keys(common).forEach(function (k) { if (_WRITE_OPTS[op.op].indexOf(k) >= 0) own[k] = common[k]; });
      return Object.assign({}, op, { options: Object.assign(own, op.options) });
    },
  };
}

// ── Console / print ───────────────────────────────────────────────────────────

function _show(x) {
  if (typeof x === "string") return x;
  if (x === undefined || typeof x === "function") return String(x);
  if (x instanceof Date) return isNaN(x.getTime()) ? "Invalid Date" : x.toISOString();
  return __stringify(x, true);
}

function print() {
  var args = Array.prototype.slice.call(arguments);
  __print("log", args.map(_show).join(" "));
}

function printjson(x) {
  __print("log", x === undefined ? "undefined" : JSON.stringify(JSON.parse(__stringify(x, true)), null, 2));
}

var console = {
  log: print,
  warn: print,
  error: function () {
    var args = Array.prototype.slice.call(arguments);
    __print("error", args.map(function (x) { return x instanceof Error ? String(x) : _show(x); }).join(" "));
  },
  info: print,
};

// ── load("name") ──────────────────────────────────────────────────────────────
// Runs a saved query from the library as a snippet in this same global context and returns its
// completion value. Nesting is capped (a snippet may load another); a cycle simply hits the cap.

var __LOAD_MAX_DEPTH = 8;
var __loadStack = [];

function load(name) {
  name = String(name);
  var chain = __loadStack.concat([name]).join(" \u2192 ");
  if (__loadStack.length >= __LOAD_MAX_DEPTH) {
    throw new Error("load(): maximum depth " + __LOAD_MAX_DEPTH + " exceeded (possible cycle): " + chain);
  }
  var src;
  try {
    src = __loadSnippet(name);
  } catch (e) {
    // Top-level failures already name the snippet; nested ones also show how we got there.
    if (__loadStack.length > 0 && e && e.message) throw new Error(e.message + " [load chain: " + chain + "]");
    throw e;
  }
  __loadStack.push(name);
  try {
    return (0, eval)(src);
  } catch (e) {
    // Say which saved query failed (an outer load() adds its own frame, so the path reads outer -> inner).
    var detail = e && e.message !== undefined ? (e.name ? e.name + ": " : "") + e.message : String(e);
    throw new Error('in saved query "' + name + '": ' + detail);
  } finally {
    __loadStack.pop();
  }
}

// ── Unsupported-method guard ──────────────────────────────────────────────────
// Wraps an API object so calling a method it lacks throws a clear message instead of a bare
// "not a function". Property reads stay undefined-safe for the engine's own probing (symbols,
// promise/JSON hooks, "_internal" fields); only a *call* of an unknown name throws.

function __guardUnknown(target, label) {
  return new Proxy(target, {
    get(t, key, receiver) {
      if (key in t) return Reflect.get(t, key, receiver);
      if (typeof key === "symbol") return undefined;
      if (key === "then" || key === "catch" || key === "finally" || key === "toJSON") return undefined;
      if (key.charAt(0) === "_") return undefined;
      return function () {
        throw new Error(label + "." + key + " is not supported in LumioNG (see Help \u2192 mongosh compatibility)");
      };
    },
  });
}

// ── Cursor ────────────────────────────────────────────────────────────────────
// Lazy cursor: does not open the host cursor until materialized.
// kind: "find" | "agg"

// Every Cursor constructed during this run, in construction order — used by __finalize() to
// derive explainHint independently of how the completion value ends up shaped (see below).
var __cursorsConstructed = [];

class Cursor {
  constructor(db, coll, kind, query, opts) {
    __cursorsConstructed.push(this);
    this._db = db;
    this._coll = coll;
    this._kind = kind;
    this._q = query;      // filter doc (find) or pipeline array (agg)
    this._o = opts || {}; // find options: sort, limit, skip, projection, hint, maxTimeMS
    this._pure = true;    // false if .map() was called — disables inline-edit in the grid
    // true if projection excludes _id — also disables inline-edit. Covers both the two-arg
    // `find(q, {_id:0})` form (projection arrives via opts here) and the chained
    // `.find(q).projection({_id:0})` form (set again by the projection() method below).
    this._noId = !!(this._o.projection && this._o.projection._id === 0);
    // look-ahead buffer for hasNext/next
    this._buf = null;     // null = not opened yet; array when open
    this._pos = 0;        // next unread row of _buf
    this._bufBytes = 0;   // byte size of the batch buffered into _buf
    this._handle = null;
    this._exhausted = false;
    this._capped = false; // true once toArray() stopped before natural exhaustion (row or byte cap)
    return __guardUnknown(this, "db." + coll + ".find()");
  }

  _set(key, value) {
    if (value === undefined || value === null) delete this._o[key];
    else this._o[key] = value;
    return this;
  }

  // Counts reach the host as plain integers, whatever wrapper the script used.
  _setInt(key, value) {
    if (value === undefined || value === null) return this._set(key, value);
    const n = _num(value);
    if (!Number.isInteger(n)) throw new Error(key + "() needs a whole number");
    return this._set(key, n);
  }

  sort(s)       { return this._set("sort", s); }
  limit(n)      { return this._setInt("limit", n); }
  skip(n)       { return this._setInt("skip", n); }
  hint(h)       { return this._set("hint", h); }
  maxTimeMS(ms) { return this._setInt("maxTimeMS", ms); }
  // No-op: mongosh script compatibility only. The Grid/Tree result views are already formatted,
  // so there is nothing for this to toggle on the display side (Rust stays display-agnostic).
  pretty()      { return this; }

  projection(p) {
    this._set("projection", p);
    if (p && p._id === 0) this._noId = true;
    return this;
  }

  // .map() materializes immediately and returns a plain array (sets _pure = false).
  map(fn) {
    this._pure = false;
    const out = [];
    this.forEach(function (d) { out.push(fn(d)); });
    return out;
  }

  // Open the host cursor and return the first batch response object (rows still raw ExtJSON).
  _open() {
    const fn = this._kind === "agg" ? __aggregate : __find;
    return JSON.parse(fn(this._db, this._coll, __stringify(this._q), __stringify(this._o)));
  }

  // Drain up to `cap` rows and __BYTE_CAP bytes (0 = unlimited), reusing a handle already opened by
  // hasNext()/next(). Sets _capped when it stopped early. Rows stay raw: callers revive them.
  _drain(cap) {
    this._ensureOpen();
    const out = this._buf.slice(this._pos);
    let bytes = this._bufBytes;
    while (!this._exhausted && (cap === 0 || out.length < cap) && (__BYTE_CAP === 0 || bytes < __BYTE_CAP)) {
      const b = JSON.parse(__cursorFetch(this._handle, 1000));
      for (let i = 0; i < b.rows.length; i++) out.push(b.rows[i]);
      bytes += b.bytes || 0;
      this._exhausted = b.exhausted;
    }
    this._capped = !this._exhausted;
    this.close();
    return out;
  }

  close() {
    if (this._handle != null) { try { __cursorClose(this._handle); } catch (_) {} }
    this._handle = null;
    this._exhausted = true;
    this._buf = [];
    this._pos = 0;
  }

  // Every row: a script computing on the result must never see a silently shortened one, so a
  // result too large for memory throws. Only __finalize applies the display cap.
  toArray() {
    const out = this._drain(0);
    if (this._capped) {
      throw new Error("toArray(): the result is too large to hold in memory. Use forEach() or for...of, or drop .toArray() to browse it page by page.");
    }
    return __revive(out);
  }

  // Iterate rows without loading all into memory at once.
  forEach(fn) {
    for (let i = 0; this.hasNext(); i++) fn(this.next(), i);
  }

  *[Symbol.iterator]() {
    try {
      while (this.hasNext()) yield this.next();
    } finally {
      this.close();
    }
  }

  // hasNext / next use a small look-ahead buffer (lazy open on first call).
  _ensureOpen() {
    if (this._buf === null) this._take(this._open());
  }

  _take(reply) {
    if (reply.handle !== undefined) this._handle = reply.handle;
    this._exhausted = reply.exhausted;
    if (reply.exhausted) this._handle = null;
    this._buf = reply.rows;
    this._pos = 0;
    this._bufBytes = reply.bytes || 0;
  }

  hasNext() {
    this._ensureOpen();
    while (this._pos >= this._buf.length && !this._exhausted) {
      this._take(JSON.parse(__cursorFetch(this._handle, 1000)));
    }
    return this._pos < this._buf.length;
  }

  next() {
    if (!this.hasNext()) throw new Error("Cursor has no more documents");
    return __revive(this._buf[this._pos++]);
  }

  count() {
    // convenience: run a count for the same query (find only)
    const n = __count(this._db, this._coll, __stringify(this._q || {}), "count");
    return Number(JSON.parse(n).$numberLong);
  }

  size() { return this.count(); }

  explain(verbosity) {
    var inner = this._kind === "agg"
      ? Object.assign({ aggregate: this._coll, pipeline: this._q, cursor: {} }, this._o)
      : Object.assign({ find: this._coll, filter: this._q }, this._o);
    var cmd = { explain: inner, verbosity: verbosity || "queryPlanner" };
    return _cmd(this._db, cmd);
  }
}

// ── Bulk builder ──────────────────────────────────────────────────────────────

function makeBulk(dbn, c, ordered) {
  var ops = [];
  var api = {
    insert(doc) { ops.push({ op: "insertOne", document: doc }); return api; },
    find(filter) {
      _filter(filter, "bulk.find");
      function push(op, fields, opts) { ops.push(_writeOp(op, filter, fields, opts)); return api; }
      return {
        update(u)      { return push("updateMany", { update: u }); },
        updateOne(u)   { return push("updateOne", { update: u }); },
        replaceOne(r)  { return push("replaceOne", { replacement: r }); },
        upsert() {
          return {
            update(u)     { return push("updateMany", { update: u }, { upsert: true }); },
            updateOne(u)  { return push("updateOne", { update: u }, { upsert: true }); },
            replaceOne(r) { return push("replaceOne", { replacement: r }, { upsert: true }); },
          };
        },
        delete()    { return push("deleteMany"); },
        remove()    { return push("deleteMany"); },
        deleteOne() { return push("deleteOne"); },
        removeOne() { return push("deleteOne"); },
      };
    },
    getOperations() { return ops.slice(); },
    toJSON() { return { ordered: ordered, ops: ops }; },
    execute(writeConcern) {
      const batch = _batch(writeConcern ? { writeConcern: writeConcern } : {}, "bulk.execute", ["writeConcern"]);
      return _runWrite(dbn, c, ordered, ops.map(batch.apply));
    },
  };
  return api;
}

function _indexName(keys) {
  return Object.keys(keys).map(function (k) {
    return k + "_" + (typeof keys[k] === "object" ? _num(keys[k]) : keys[k]);
  }).join("_");
}

// ── Collection ────────────────────────────────────────────────────────────────

function makeColl(dbn, c) {
  return __guardUnknown({
    find(q, p, options) {
      const opts = _clean(options);
      if (p) { opts.projection = p; }
      return new Cursor(dbn, c, "find", q || {}, opts);
    },

    findOne(q, p, options) {
      const rows = this.find(q, p, options).limit(1).toArray();
      return rows.length > 0 ? rows[0] : null;
    },

    aggregate(pipeline, options) {
      // mongosh also accepts the stages as separate arguments.
      if (pipeline && !Array.isArray(pipeline)) {
        return new Cursor(dbn, c, "agg", Array.prototype.slice.call(arguments), {});
      }
      return new Cursor(dbn, c, "agg", pipeline || [], _clean(options));
    },

    countDocuments(q, options) {
      const opts = _clean(options);
      if (Object.keys(opts).length === 0) {
        const n = __count(dbn, c, __stringify(q || {}), "count");
        return Number(JSON.parse(n).$numberLong);
      }
      const stages = [{ $match: q || {} }];
      if (opts.skip) stages.push({ $skip: opts.skip });
      if (opts.limit) stages.push({ $limit: opts.limit });
      stages.push({ $count: "n" });
      delete opts.skip;
      delete opts.limit;
      const rows = _rows(JSON.parse(__aggregate(dbn, c, __stringify(stages), __stringify(opts))));
      return rows.length > 0 ? _num(rows[0].n) : 0;
    },

    estimatedDocumentCount() {
      const n = __count(dbn, c, "{}", "estimated");
      return Number(JSON.parse(n).$numberLong);
    },

    distinct(field, q, options) {
      const opts = _clean(options);
      if (Object.keys(opts).length > 0) {
        return _cmd(dbn, Object.assign({ distinct: c, key: field, query: q || {} }, opts)).values;
      }
      return __parse(__distinct(dbn, c, field, __stringify(q || {})));
    },

    // Convenience alias used in some mongosh scripts
    count(q) {
      const mode = q ? "count" : "estimated";
      const n = __count(dbn, c, __stringify(q || {}), mode);
      return Number(JSON.parse(n).$numberLong);
    },

    getName() { return c; },
    getFullName() { return dbn + "." + c; },

    // ── Write methods ──────────────────────────────────────────────────────
    insertOne(doc, opts) {
      return _runWrite(dbn, c, true, [{ op: "insertOne", document: doc, options: _pick(opts, _WRITE_OPTS.insertOne, "insertOne") }]);
    },
    insertMany(docs, opts) {
      const batch = _batch(opts, "insertMany", _WRITE_OPTS.insertMany);
      return _runWrite(dbn, c, batch.ordered, [batch.apply({ op: "insertMany", documents: docs })]);
    },
    insert(docOrDocs, opts) {
      return Array.isArray(docOrDocs)
        ? this.insertMany(docOrDocs, opts)
        : this.insertOne(docOrDocs, opts);
    },
    updateOne(filter, update, opts) {
      return _runWrite(dbn, c, true, [_writeOp("updateOne", filter, { update: update }, opts)]);
    },
    updateMany(filter, update, opts) {
      return _runWrite(dbn, c, true, [_writeOp("updateMany", filter, { update: update }, opts)]);
    },
    update(filter, update, opts) {
      const rest = _clean(opts);
      const multi = !!rest.multi;
      delete rest.multi;
      return multi ? this.updateMany(filter, update, rest) : this.updateOne(filter, update, rest);
    },
    replaceOne(filter, replacement, opts) {
      return _runWrite(dbn, c, true, [_writeOp("replaceOne", filter, { replacement: replacement }, opts)]);
    },
    deleteOne(filter, opts) { return _runWrite(dbn, c, true, [_writeOp("deleteOne", filter, {}, opts)]); },
    deleteMany(filter, opts) { return _runWrite(dbn, c, true, [_writeOp("deleteMany", filter, {}, opts)]); },
    remove(filter, options) {
      const rest = options !== null && typeof options === "object" ? _clean(options) : { justOne: !!options };
      const one = !!rest.justOne;
      delete rest.justOne;
      return one ? this.deleteOne(filter, rest) : this.deleteMany(filter, rest);
    },

    bulkWrite(ops, opts) {
      var batch = _batch(opts, "bulkWrite", ["writeConcern", "bypassDocumentValidation", "comment", "let"]);
      var mapped = ops.map(function (o) {
        var op = Object.keys(o)[0];
        var spec = o[op] || {};
        if (op === "insertOne") return { op: op, document: spec.document };
        if (!_WRITE_OPTS[op]) throw new Error("Unknown bulkWrite operation");
        var opts = _clean(spec);
        delete opts.filter;
        delete opts.update;
        delete opts.replacement;
        var fields = op === "replaceOne" ? { replacement: spec.replacement } : op.indexOf("update") === 0 ? { update: spec.update } : {};
        return _writeOp(op, spec.filter, fields, opts);
      });
      return _runWrite(dbn, c, batch.ordered, mapped.map(batch.apply));
    },

    initializeOrderedBulkOp()   { return makeBulk(dbn, c, true); },
    initializeUnorderedBulkOp() { return makeBulk(dbn, c, false); },

    // findAndModify family → findAndModify command (gated by read-only on the command channel)
    _findAndModify(method, filter, change, options) {
      var opts = _pick(options, ["upsert", "returnNewDocument", "returnDocument", "returnOriginal", "sort", "projection", "fields",
        "arrayFilters", "collation", "hint", "let", "comment", "maxTimeMS", "writeConcern", "bypassDocumentValidation"], method);
      var cmd = Object.assign({ findAndModify: c, query: _filter(filter, method) }, change);
      if (opts.returnNewDocument || opts.returnDocument === "after" || opts.returnOriginal === false) cmd.new = true;
      if (opts.projection || opts.fields) cmd.fields = opts.projection || opts.fields;
      ["returnNewDocument", "returnDocument", "returnOriginal", "projection", "fields"].forEach(function (k) { delete opts[k]; });
      var r = _cmd(dbn, Object.assign(cmd, opts));
      return r.value != null ? r.value : null;
    },
    findOneAndUpdate(filter, update, opts) {
      // The command replaces the whole document when the update has no operators.
      if (!Array.isArray(update) && !(update && String(Object.keys(update)[0]).charAt(0) === "$")) {
        throw new Error("findOneAndUpdate() needs update operators such as $set; use findOneAndReplace() to replace the document");
      }
      return this._findAndModify("findOneAndUpdate", filter, { update: update }, opts);
    },
    findOneAndReplace(filter, replacement, opts) {
      if (!replacement || String(Object.keys(replacement)[0]).charAt(0) === "$") {
        throw new Error("findOneAndReplace() needs a replacement document without update operators");
      }
      return this._findAndModify("findOneAndReplace", filter, { update: replacement }, opts);
    },
    findOneAndDelete(filter, opts) {
      return this._findAndModify("findOneAndDelete", filter, { remove: true }, opts);
    },
    findAndModify(spec) {
      var opts = _clean(spec);
      var change = opts.remove ? { remove: true } : { update: opts.update };
      if (opts.new) opts.returnNewDocument = true;
      var query = opts.query;
      ["query", "update", "remove", "new"].forEach(function (k) { delete opts[k]; });
      return this._findAndModify("findAndModify", query, change, opts);
    },

    // ── Indexes / DDL (route through runCommand; read-only enforced in Rust) ──
    createIndex(keys, opts) {
      var spec = Object.assign({ key: keys }, opts || {});
      if (!spec.name) {
        spec.name = _indexName(keys);
      }
      return _cmd(dbn, { createIndexes: c, indexes: [spec] });
    },
    createIndexes(keysArray, opts) {
      var indexes = (keysArray || []).map(function (keys) {
        var spec = Object.assign({ key: keys }, opts || {});
        if (!spec.name) {
          spec.name = _indexName(keys);
        }
        return spec;
      });
      return _cmd(dbn, { createIndexes: c, indexes: indexes });
    },
    dropIndex(index) {
      return _cmd(dbn, { dropIndexes: c, index: index });
    },
    dropIndexes(index) {
      return _cmd(dbn, { dropIndexes: c, index: index || "*" });
    },
    getIndexes() { return _rows(JSON.parse(__cursorCommand(dbn, __stringify({ listIndexes: c })))); },
    hideIndex(index) {
      var key = typeof index === "string" ? "name" : "keyPattern";
      var mod = { index: {} };
      mod.index[key] = index;
      mod.index.hidden = true;
      return _cmd(dbn, { collMod: c, index: mod.index });
    },
    unhideIndex(index) {
      var key = typeof index === "string" ? "name" : "keyPattern";
      var idx = {};
      idx[key] = index;
      idx.hidden = false;
      return _cmd(dbn, { collMod: c, index: idx });
    },
    reIndex() {
      return _cmd(dbn, { reIndex: c });
    },
    drop() {
      return _cmd(dbn, { drop: c });
    },
    renameCollection(target, dropTarget) {
      // renameCollection is an admin command: full namespaces, run against admin db.
      var cmd = { renameCollection: dbn + "." + c, to: dbn + "." + target };
      if (dropTarget) cmd.dropTarget = true;
      return _cmd("admin", cmd);
    },

    // ── Collection admin ──────────────────────────────────────────────────
    stats(scale) {
      var cmd = { collStats: c };
      if (scale !== undefined) cmd.scale = scale;
      return _cmd(dbn, cmd);
    },
    dataSize()       { return _num(this.stats().size); },
    storageSize()    { return _num(this.stats().storageSize); },
    totalIndexSize() { return _num(this.stats().totalIndexSize); },
    totalSize() {
      var s = this.stats();
      return _num(s.storageSize) + _num(s.totalIndexSize);
    },
    isCapped()       { return !!this.stats().capped; },
    validate(opts) {
      var cmd = { validate: c };
      if (opts && opts.full) cmd.full = true;
      if (opts && opts.repair) cmd.repair = true;
      return _cmd(dbn, cmd);
    },
    latencyStats(opts) {
      var stage = { $collStats: { latencyStats: { histograms: !!(opts && opts.histograms) } } };
      return new Cursor(dbn, c, "agg", [stage], {}).toArray();
    },
    explain(verbosity) {
      var v = verbosity || "queryPlanner";
      var dbn_ = dbn, c_ = c;
      return {
        find(q, p) {
          var inner = { find: c_, filter: q || {} };
          if (p) inner.projection = p;
          return _cmd(dbn_, { explain: inner, verbosity: v });
        },
        aggregate(pipeline) {
          var inner = { aggregate: c_, pipeline: pipeline || [], cursor: {} };
          return _cmd(dbn_, { explain: inner, verbosity: v });
        },
        count(q) {
          var inner = { count: c_, query: q || {} };
          return _cmd(dbn_, { explain: inner, verbosity: v });
        },
      };
    },
  }, "db." + c);
}

// ── Database ──────────────────────────────────────────────────────────────────

function makeDb(name) {
  const d = {
    getName()         { return name; },
    getSiblingDB(n)   { return makeDb(n); },
    getCollection(c)  { return makeColl(name, c); },
    getCollectionNames() { return JSON.parse(__listCollections(name)); },
    runCommand(cmd)   { return __parse(__runCommand(name, __stringify(cmd))); },
    adminCommand(cmd) { return __parse(__adminCommand(__stringify(cmd))); },

    // ── Database diagnostics ──────────────────────────────────────────────
    stats(scale) {
      var cmd = { dbStats: 1 };
      if (scale !== undefined) cmd.scale = scale;
      return _cmd(name, cmd);
    },
    serverStatus(opts) {
      return _admin(Object.assign({ serverStatus: 1 }, opts || {}));
    },
    hostInfo()         { return _admin({ hostInfo: 1 }); },
    currentOp(arg) {
      var cmd = { currentOp: 1 };
      if (arg && typeof arg === "object") Object.assign(cmd, arg);
      else if (arg === true) cmd.$all = true;
      return _admin(cmd);
    },
    killOp(opid)       { return _admin({ killOp: 1, op: opid }); },
    serverBuildInfo()  { return _admin({ buildInfo: 1 }); },
    serverCmdLineOpts(){ return _admin({ getCmdLineOpts: 1 }); },
    version()          { return this.serverBuildInfo().version; },
    hello()            { return _cmd(name, { hello: 1 }); },
    commandHelp(cmdName) {
      var cmd = {}; cmd[cmdName] = 1; cmd.help = true;
      return _cmd(name, cmd);
    },
    listCommands()     { return _cmd(name, { listCommands: 1 }); },
    getProfilingStatus() { return _cmd(name, { profile: -1 }); },
    setProfilingLevel(level, opts) {
      var cmd = { profile: level };
      if (opts && opts.slowms !== undefined) cmd.slowms = opts.slowms;
      if (opts && opts.sampleRate !== undefined) cmd.sampleRate = opts.sampleRate;
      return _cmd(name, cmd);
    },
    getLogComponents() {
      var r = _admin({ getParameter: 1, logComponentVerbosity: 1 });
      return r.logComponentVerbosity;
    },
    setLogLevel(level, component) {
      var verbosity = {};
      if (component) {
        // Dotted path e.g. "storage.journal" → nested {storage:{journal:{verbosity:level}}}
        var parts = component.split(".");
        var node = verbosity;
        for (var i = 0; i < parts.length; i++) {
          node[parts[i]] = (i === parts.length - 1) ? { verbosity: level } : {};
          node = node[parts[i]];
        }
      } else {
        verbosity.verbosity = level;
      }
      return _admin({ setParameter: 1, logComponentVerbosity: verbosity });
    },
    getLog(logName)    { return _admin({ getLog: logName || "global" }); },

    // ── DDL & database utilities ──────────────────────────────────────────
    createCollection(collName, opts) {
      return _cmd(name, Object.assign({ create: collName }, opts || {}));
    },
    createView(viewName, source, pipeline, opts) {
      var cmd = Object.assign({ create: viewName, viewOn: source, pipeline: pipeline || [] }, opts || {});
      return _cmd(name, cmd);
    },
    dropDatabase()     { return _cmd(name, { dropDatabase: 1 }); },
    getCollectionInfos(filter) {
      var cmd = { listCollections: 1 };
      if (filter) cmd.filter = filter;
      return _rows(JSON.parse(__cursorCommand(name, __stringify(cmd))));
    },
    aggregate(pipeline, opts) {
      // A plain array, plus toArray() so mongosh scripts that treat it as a cursor work.
      var rows = _rows(JSON.parse(__aggregate(name, "", __stringify(pipeline || []), __stringify(_clean(opts)))));
      Object.defineProperty(rows, "toArray", { value: function () { return rows; } });
      return rows;
    },

    // ── User management (run against the owning db) ───────────────────────
    createUser(userObj, writeConcern) {
      userObj = userObj || {};
      var cmd = { createUser: userObj.user, pwd: userObj.pwd, roles: userObj.roles || [] };
      if (userObj.customData) cmd.customData = userObj.customData;
      if (userObj.mechanisms) cmd.mechanisms = userObj.mechanisms;
      if (userObj.authenticationRestrictions) cmd.authenticationRestrictions = userObj.authenticationRestrictions;
      if (writeConcern) cmd.writeConcern = writeConcern;
      return _cmd(name, cmd);
    },
    dropUser(username, writeConcern) {
      var cmd = { dropUser: username };
      if (writeConcern) cmd.writeConcern = writeConcern;
      return _cmd(name, cmd);
    },
    dropAllUsers()     { return _cmd(name, { dropAllUsersFromDatabase: 1 }); },
    updateUser(username, update) {
      return _cmd(name, Object.assign({ updateUser: username }, update || {}));
    },
    changeUserPassword(username, pwd) {
      return _cmd(name, { updateUser: username, pwd: pwd });
    },
    grantRolesToUser(username, roles) {
      return _cmd(name, { grantRolesToUser: username, roles: roles || [] });
    },
    revokeRolesFromUser(username, roles) {
      return _cmd(name, { revokeRolesFromUser: username, roles: roles || [] });
    },
    getUser(username, args) {
      var cmd = { usersInfo: { user: username, db: name } };
      if (args) Object.assign(cmd, args);
      var r = _cmd(name, cmd);
      return (r.users && r.users[0]) || null;
    },
    getUsers(args) {
      var cmd = { usersInfo: 1 };
      if (args) Object.assign(cmd, args);
      var r = _cmd(name, cmd);
      return r.users || [];
    },

    // ── Role management ───────────────────────────────────────────────────
    createRole(roleObj, writeConcern) {
      roleObj = roleObj || {};
      var cmd = { createRole: roleObj.role, privileges: roleObj.privileges || [], roles: roleObj.roles || [] };
      if (roleObj.authenticationRestrictions) cmd.authenticationRestrictions = roleObj.authenticationRestrictions;
      if (writeConcern) cmd.writeConcern = writeConcern;
      return _cmd(name, cmd);
    },
    dropRole(rolename, writeConcern) {
      var cmd = { dropRole: rolename };
      if (writeConcern) cmd.writeConcern = writeConcern;
      return _cmd(name, cmd);
    },
    dropAllRoles()     { return _cmd(name, { dropAllRolesFromDatabase: 1 }); },
    updateRole(rolename, update) {
      return _cmd(name, Object.assign({ updateRole: rolename }, update || {}));
    },
    getRole(rolename, args) {
      var cmd = { rolesInfo: { role: rolename, db: name } };
      if (args) Object.assign(cmd, args);
      var r = _cmd(name, cmd);
      return (r.roles && r.roles[0]) || null;
    },
    getRoles(args) {
      var cmd = { rolesInfo: 1 };
      if (args) Object.assign(cmd, args);
      var r = _cmd(name, cmd);
      return r.roles || [];
    },
    grantPrivilegesToRole(rolename, privileges) {
      return _cmd(name, { grantPrivilegesToRole: rolename, privileges: privileges || [] });
    },
    revokePrivilegesFromRole(rolename, privileges) {
      return _cmd(name, { revokePrivilegesFromRole: rolename, privileges: privileges || [] });
    },
    grantRolesToRole(rolename, roles) {
      return _cmd(name, { grantRolesToRole: rolename, roles: roles || [] });
    },
    revokeRolesFromRole(rolename, roles) {
      return _cmd(name, { revokeRolesFromRole: rolename, roles: roles || [] });
    },
  };

  // Proxy so db.collName works as db.getCollection("collName")
  return new Proxy(d, {
    get(target, key) {
      if (key in target) return target[key];
      // Skip Symbol and internal JS properties
      if (typeof key === "symbol") return undefined;
      if (key === "then" || key === "catch" || key === "finally") return undefined;
      return makeColl(name, key);
    },
  });
}

// ── db global ─────────────────────────────────────────────────────────────────
var db = makeDb(__DBNAME);

// ── rs.* (replication) ──────────────────────────────────────────────────────────
var rs = __guardUnknown({
  status()  { return _admin({ replSetGetStatus: 1 }); },
  conf()    { var r = _admin({ replSetGetConfig: 1 }); return r.config || r; },
  config()  { return this.conf(); },
  initiate(cfg) { return _admin({ replSetInitiate: cfg || {} }); },
  reconfig(cfg, opts) {
    var cmd = { replSetReconfig: cfg, force: !!(opts && opts.force) };
    return _admin(cmd);
  },
  add(hostOrCfg, arbiterOnly) {
    var cfg = this.conf();
    var maxId = -1;
    for (var i = 0; i < cfg.members.length; i++) if (cfg.members[i]._id > maxId) maxId = cfg.members[i]._id;
    // Copy object input so we never mutate the caller's member object (aliasing).
    var member = (typeof hostOrCfg === "string") ? { _id: maxId + 1, host: hostOrCfg } : Object.assign({}, hostOrCfg);
    if (member._id === undefined) member._id = maxId + 1;
    if (arbiterOnly) member.arbiterOnly = true;
    cfg.members.push(member);
    cfg.version = (cfg.version || 1) + 1;
    return this.reconfig(cfg);
  },
  addArb(host) { return this.add(host, true); },
  remove(host) {
    var cfg = this.conf();
    cfg.members = cfg.members.filter(function (m) { return m.host !== host; });
    cfg.version = (cfg.version || 1) + 1;
    return this.reconfig(cfg);
  },
  freeze(secs)   { return _admin({ replSetFreeze: secs || 0 }); },
  stepDown(secs, catchUp) {
    var cmd = { replSetStepDown: secs || 60 };
    if (catchUp !== undefined) cmd.secondaryCatchUpPeriodSecs = catchUp;
    return _admin(cmd);
  },
  syncFrom(host) { return _admin({ replSetSyncFrom: host }); },
  // Best-effort: derived summaries printed to the console.
  printReplicationInfo()          { printjson(this.status()); },
  printSecondaryReplicationInfo() { printjson(this.status()); },
}, "rs");

// mongosh stores the switch in config.settings; there is no command for it.
function _setAutoSplit(enabled) {
  return _runWrite("config", "settings", true, [_writeOp("updateOne", { _id: "autosplit" }, { update: { $set: { enabled: enabled } } }, { upsert: true })]);
}

// ── sh.* (sharding) ─────────────────────────────────────────────────────────────
var sh = __guardUnknown({
  status() {
    // Simplified: shard list + balancer state (mongosh's full formatted status reads config.*).
    return {
      shards: _admin({ listShards: 1 }).shards || [],
      balancer: _admin({ balancerStatus: 1 }),
    };
  },
  enableSharding(dbName, primaryShard) {
    var cmd = { enableSharding: dbName };
    if (primaryShard) cmd.primaryShard = primaryShard;
    return _admin(cmd);
  },
  shardCollection(ns, key, unique, opts) {
    var cmd = Object.assign({ shardCollection: ns, key: key, unique: !!unique }, opts || {});
    return _admin(cmd);
  },
  addShard(uri, name) {
    var cmd = { addShard: uri };
    if (name) cmd.name = name;
    return _admin(cmd);
  },
  addShardToZone(shard, zone)      { return _admin({ addShardToZone: shard, zone: zone }); },
  removeShardFromZone(shard, zone) { return _admin({ removeShardFromZone: shard, zone: zone }); },
  updateZoneKeyRange(ns, min, max, zone) {
    return _admin({ updateZoneKeyRange: ns, min: min, max: max, zone: zone });
  },
  moveChunk(ns, query, destination) {
    return _admin({ moveChunk: ns, find: query, to: destination });
  },
  splitAt(ns, middle)  { return _admin({ split: ns, middle: middle }); },
  splitFind(ns, query) { return _admin({ split: ns, find: query }); },
  startBalancer()      { return _admin({ balancerStart: 1 }); },
  stopBalancer()       { return _admin({ balancerStop: 1 }); },
  getBalancerState()   { return _admin({ balancerStatus: 1 }).mode !== "off"; },
  isBalancerRunning()  { return _admin({ balancerStatus: 1 }); },
  enableAutoSplit()    { return _setAutoSplit(true); },
  disableAutoSplit()   { return _setAutoSplit(false); },
}, "sh");

// ── __finalize ────────────────────────────────────────────────────────────────
// Called by the engine (Task 7) on the completion value of the user script.
// Returns a tagged object the engine maps to ResultDisplay.
//
// Tags:
//   { t: "cursorRef", kind, db, coll, q, o } — pure Cursor (no .map(), no {_id:0} projection,
//                                              no $out/$merge): a query recipe, NOT materialized.
//                                              The frontend re-runs it via query_page/aggregate.
//                                              Also `reshaped` (see _pipelineReshapes): read-only.
//   { t: "cursor", pure, reshaped, src, rows, capped } — Cursor (row cap applied in toArray() via __CAP/
//                                              __BYTE_CAP; `capped` flags early stop to the engine)
//   { t: "array",  rows }              — plain array
//   { t: "none" }                      — undefined, null, function
//   { t: "value",  json }              — any other value, serialized
//
// Every tag above also carries a sibling `explainHint: {kind, db, coll, q, o} | null` —
// the query of the single Cursor constructed during this run, if exactly one was (regardless of
// `.map()`/`.forEach()`/`.toArray()`). Zero or multiple Cursors constructed (loops, several
// queries) yields null: there is no single query left to explain.
//
// Note: "ack" (write-result) is reserved for Slice 2 write commands.
// Note: engine.rs's classify() still re-applies the row cap on `rows` as defense in depth, but
//       `capped` is the source of truth for whether the result was truncated (row OR byte cap).

// Scans a Canonical-ExtJSON aggregation pipeline (plain JS array of stage objects) for a
// top-level $out/$merge stage. Mirrors host/mod.rs's own pipeline_writes check: the recipe bypass
// re-runs the pipeline on every count and every page turn, so a write stage must never take
// this path (it would re-run the write as a side effect of browsing results).
function _hasWriteStage(pipeline) {
  if (!Array.isArray(pipeline)) return false;
  for (var i = 0; i < pipeline.length; i++) {
    var stage = pipeline[i];
    if (stage && (Object.prototype.hasOwnProperty.call(stage, "$out") ||
                  Object.prototype.hasOwnProperty.call(stage, "$merge"))) {
      return true;
    }
  }
  return false;
}

// True unless every stage passes the source documents through unchanged apart from hidden fields:
// $match / $sort / $skip / $limit / $sample, and $project / $unset that only include or exclude
// plain fields while keeping `_id`. Rows of any other pipeline do not map 1:1 onto source
// documents by `_id`, so the grid must not edit or delete through them (read-only result).
function _pipelineReshapes(pipeline) {
  if (!Array.isArray(pipeline)) return true;
  for (var i = 0; i < pipeline.length; i++) {
    var stage = pipeline[i];
    if (!stage || typeof stage !== "object" || Array.isArray(stage)) return true;
    var keys = Object.keys(stage);
    if (keys.length !== 1) return true;
    var op = keys[0];
    var arg = stage[op];
    if (op === "$match" || op === "$sort" || op === "$skip" || op === "$limit" || op === "$sample") continue;
    if (op === "$project" && _plainProjection(arg)) continue;
    if (op === "$unset" && _plainUnset(arg)) continue;
    return true;
  }
  return false;
}

// `{field: 0|1|true|false, ...}` that keeps `_id` (no computed fields, no nested specs).
function _plainProjection(p) {
  if (!p || typeof p !== "object" || Array.isArray(p)) return false;
  var keys = Object.keys(p);
  if (keys.length === 0) return false;
  for (var i = 0; i < keys.length; i++) {
    var v = p[keys[i]];
    if (typeof v !== "number" && typeof v !== "boolean") return false;
    if (_isIdPath(keys[i]) && !v) return false;
  }
  return true;
}

function _plainUnset(u) {
  var list = typeof u === "string" ? [u] : u;
  if (!Array.isArray(list) || list.length === 0) return false;
  for (var i = 0; i < list.length; i++) {
    if (typeof list[i] !== "string" || _isIdPath(list[i])) return false;
  }
  return true;
}

function _isIdPath(path) {
  return path === "_id" || path.indexOf("_id.") === 0;
}

// The paged re-run only knows filter/pipeline, sort, projection, skip and limit.
function _pageable(cur) {
  return Object.keys(cur._o).every(function (k) {
    return cur._kind === "find" && ["sort", "projection", "skip", "limit"].indexOf(k) >= 0;
  });
}

function __explainHint() {
  if (__cursorsConstructed.length !== 1) return null;
  var cur = __cursorsConstructed[0];
  return { kind: cur._kind, db: cur._db, coll: cur._coll, q: cur._q, o: cur._o };
}

function __finalize(v) {
  // async functions parse fine (valid QuickJS syntax) but this engine never drains the
  // microtask queue, so their return value is always an unresolved Promise — surface that
  // plainly instead of letting an opaque object reach the grid/console.
  if (typeof Promise !== "undefined" && v instanceof Promise) {
    throw new Error(
      "Script returned an unresolved Promise — this engine runs synchronously (mongosh-style) and does not support async/await.",
    );
  }

  var explainHint = __explainHint();

  if (v instanceof Cursor) {
    var pipelineUnsafe = v._kind === "agg" && _hasWriteStage(v._q);
    var reshaped = v._kind === "agg" && _pipelineReshapes(v._q);
    // v._buf === null means the host query was never opened (no hasNext()/next() call yet).
    // If it HAS been opened, a row may already be buffered and a host handle may be open —
    // bypassing here would silently drop that row and leak the handle (toArray() is what
    // drains the buffer and closes the handle), so fall through to the materialize path.
    if (v._pure && !v._noId && !pipelineUnsafe && v._buf === null && _pageable(v)) {
      __stringify(v._q); // throws on a value that cannot be sent
      // Pure cursor, no .map(), no {_id:0} projection, no $out/$merge: return the query
      // "recipe" instead of materializing anything. The frontend pages this directly via
      // query_page/aggregate (Rust only) — no rows ever cross into QuickJS's JS heap.
      // A `reshaped` pipeline is paged the same way but its rows are read-only.
      return { t: "cursorRef", kind: v._kind, db: v._db, coll: v._coll, q: v._q, o: v._o, reshaped: reshaped, explainHint: explainHint };
    }
    const rows = v._drain(typeof __CAP !== "undefined" ? __CAP : 0);
    return {
      t: "cursor",
      pure: v._pure && !v._noId && !reshaped,
      reshaped: reshaped,
      src: { db: v._db, coll: v._coll },
      rows: rows,
      capped: v._capped,
      explainHint: explainHint,
    };
  }

  if (Array.isArray(v)) {
    return { t: "array", rows: v, explainHint: explainHint };
  }

  if (v === undefined || v === null || typeof v === "function") {
    return { t: "none", explainHint: explainHint };
  }

  return { t: "value", json: __stringify(v, true), explainHint: explainHint };
}
