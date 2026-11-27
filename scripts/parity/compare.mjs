const relevantHeaders = [
  'content-type', 'cache-control', 'pragma', 'expires', 'vary', 'www-authenticate',
  'access-control-allow-origin', 'access-control-allow-methods', 'access-control-allow-headers',
  'content-security-policy', 'x-content-type-options', 'location',
];
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;

export class IdMap {
  node = new Map();
  rust = new Map();
  capture(label, left, right) {
    if (typeof left !== 'string' || typeof right !== 'string' || !uuid.test(left) || !uuid.test(right)) {
      throw new Error('Generated ID is not a UUID v4');
    }
    if (this.node.has(left) || this.rust.has(right) ||
        [...this.node.values()].includes(label)) throw new Error('Generated ID mapping is not bijective');
    this.node.set(left, label);
    this.rust.set(right, label);
  }
  canonical(value, side) {
    if (typeof value === 'string') {
      for (const [id, label] of this[side]) value = value.replaceAll(id, `<id:${label}>`);
      return value;
    }
    if (Array.isArray(value)) return value.map((item) => this.canonical(item, side));
    if (value !== null && typeof value === 'object') {
      const result = Object.create(null);
      for (const [key, item] of Object.entries(value)) {
        const mapped = this.canonical(key, side);
        if (Object.hasOwn(result, mapped)) throw new Error('ID normalization key collision');
        result[mapped] = this.canonical(item, side);
      }
      return result;
    }
    return value;
  }
  actual(label, side) {
    const entry = [...this[side]].find(([, value]) => value === label);
    if (!entry) throw new Error('Referenced ID was not captured');
    return entry[0];
  }
}

// No epsilon, rounding, string/number coercion, array sorting or missing/null equivalence.
export function difference(left, right, path = '$') {
  if (typeof left !== typeof right) return { kind: 'type', path };
  if (typeof left === 'number') {
    return Number.isFinite(left) && Number.isFinite(right) && Object.is(left, right)
      ? null : { kind: 'number', path };
  }
  if (left === right) return null;
  if (left === null || right === null) return { kind: 'null', path };
  if (typeof left !== 'object') return { kind: 'value', path };
  if (Array.isArray(left) !== Array.isArray(right)) return { kind: 'type', path };
  if (Array.isArray(left)) {
    if (left.length !== right.length) return { kind: 'length', path };
    for (let i = 0; i < left.length; i++) {
      const diff = difference(left[i], right[i], `${path}[${i}]`);
      if (diff) return diff;
    }
    return null;
  }
  const keys = Object.keys(left).sort();
  if (JSON.stringify(keys) !== JSON.stringify(Object.keys(right).sort())) return { kind: 'keys', path };
  for (const key of keys) {
    const diff = difference(left[key], right[key], `${path}.${key}`);
    if (diff) return diff;
  }
  return null;
}

function normalizeHeader(name, value) {
  if (value === null) return null;
  // HTTP list order and media-type whitespace/case are not semantic.
  if (name === 'content-type') return value.toLowerCase().replace(/;\s*/g, ';');
  if (['vary', 'cache-control', 'access-control-allow-methods', 'access-control-allow-headers'].includes(name)) {
    return value.split(',').map((part) => part.trim().toLowerCase()).sort().join(',');
  }
  return value;
}

export async function readResponse(response, method = 'GET') {
  const text = await response.text();
  const headers = Object.fromEntries(relevantHeaders.map((key) => [
    key, normalizeHeader(key, response.headers.get(key)),
  ]));
  if (method === 'HEAD' || response.status === 204) {
    if (text !== '') throw new Error('Unexpected response body');
    return { status: response.status, headers, body: null };
  }
  const body = headers['content-type']?.includes('json') ? JSON.parse(text, (_key, value) => {
    if (typeof value === 'number' && (!Number.isFinite(value) ||
        (Number.isInteger(value) && !Number.isSafeInteger(value)))) {
      throw new Error('JSON numeric value cannot be compared losslessly');
    }
    return value;
  }) : text;
  return { status: response.status, headers, body };
}

function volatilePaths(path) {
  if (path === '/healthz') return [['uptime', 'uptime']];
  if (path === '/api/expenses') return [['workbook.fetchedAt', 'timestamp']];
  if (path === '/api/workbook/status') return [['fetchedAt', 'timestamp'], ['workbook.fetchedAt', 'timestamp']];
  if (path === '/api/esop/status') return [['fetchedAt', 'timestamp']];
  if (path === '/api/backup/excel') return [['syncedAt', 'timestamp']];
  if (path === '/api/esop/market') return [
    ['stock.fetchedAt', 'timestamp'], ['fx.fetchedAt', 'timestamp'], ['fetchedAt', 'timestamp'],
  ];
  if (path === '/api/esop') return [
    ['assumptions.usdNisRateUpdatedAt', 'nullable-timestamp'],
    ['assumptions.currentPriceUsdUpdatedAt', 'nullable-timestamp'],
  ];
  if (['/api/esop/market/update', '/api/esop/market-values/update', '/api/esop/settings/update'].includes(path)) return [
    ['stock.fetchedAt', 'timestamp'], ['fx.fetchedAt', 'timestamp'], ['fetchedAt', 'timestamp'],
    ['esop.assumptions.usdNisRateUpdatedAt', 'nullable-timestamp'],
    ['esop.assumptions.currentPriceUsdUpdatedAt', 'nullable-timestamp'],
  ];
  return [];
}

function normalizeVolatile(body, path) {
  const clone = structuredClone(body);
  for (const [pointer, kind] of volatilePaths(path)) {
    const parts = pointer.split('.');
    let target = clone;
    for (const part of parts.slice(0, -1)) target = target?.[part];
    const key = parts.at(-1);
    if (target === null || typeof target !== 'object' || !Object.hasOwn(target, key)) continue;
    const value = target[key];
    if (kind === 'nullable-timestamp' && value === null) continue;
    const valid = kind === 'uptime'
      ? typeof value === 'number' && Number.isFinite(value) && value >= 0
      : typeof value === 'string' && /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/.test(value) &&
        Number.isFinite(Date.parse(value));
    if (!valid) throw new Error('Invalid volatile field type or format');
    target[key] = `<volatile:${kind}>`;
  }
  return clone;
}

export function compareResponses(node, rust, path, ids = new IdMap()) {
  return difference(
    { ...node, body: ids.canonical(normalizeVolatile(node.body, path), 'node') },
    { ...rust, body: ids.canonical(normalizeVolatile(rust.body, path), 'rust') },
  );
}

export const readOnlyPaths = [
  '/healthz', '/api/config', '/api/demo', '/api/account', '/api/cards', '/api/pots',
  '/api/ledger', '/api/recurring', '/api/settings', '/api/forecast',
];

export function assertReadOnlyRequest(base, path, method) {
  const url = new URL(base);
  if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password ||
      url.pathname !== '/' || url.search || url.hash) throw new Error('Expected an HTTP origin without credentials');
  if (method !== 'GET' || !readOnlyPaths.includes(path)) throw new Error('Read-only mode rejects this request');
  if (url.protocol !== 'https:' && !['127.0.0.1', '[::1]', 'localhost'].includes(url.hostname)) {
    throw new Error('Remote read-only targets require HTTPS');
  }
  return new URL(path, url);
}
