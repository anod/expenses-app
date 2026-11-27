// This file is loaded only by the isolated parity runner, never by the deployed server.
import { readFileSync, realpathSync } from 'node:fs';
import { dirname, isAbsolute, relative, resolve, sep } from 'node:path';
import { createRequire } from 'node:module';
import { syncBuiltinESMExports } from 'node:module';

const root = process.env.PARITY_ROOT;
const mock = process.env.PARITY_MOCK_ORIGIN;
const side = process.env.PARITY_MOCK_SIDE;
if (process.env.NODE_ENV !== 'test' || !root || !mock || !['node', 'rust'].includes(side)) throw new Error('Parity preload requires an isolated test run');
const marker = JSON.parse(readFileSync(resolve(root, '.parity-isolation.json'), 'utf8'));
const db = realpathSync(dirname(process.env.DB_PATH ?? ''));
const rel = relative(realpathSync(root), db);
if (marker.kind !== 'expenses-parity-v1' || !rel || rel.startsWith(`..${sep}`) || isAbsolute(rel)) {
  throw new Error('Parity DB is outside the disposable workspace');
}
const mockUrl = new URL(mock);
if (mockUrl.protocol !== 'http:' || mockUrl.hostname !== '127.0.0.1' || mockUrl.pathname !== '/') {
  throw new Error('Parity fixture service must use IPv4 loopback');
}

const fetchOriginal = globalThis.fetch;
globalThis.fetch = (input, init) => {
  const original = input instanceof Request ? input.url : String(input);
  const url = new URL(original);
  let target = url;
  if (url.origin === 'https://login.microsoftonline.com' && url.pathname.endsWith('/discovery/v2.0/keys')) {
    target = new URL('/jwks', mockUrl);
  } else if (url.origin === 'https://query1.finance.yahoo.com' && url.pathname.startsWith('/v8/finance/chart/')) {
    target = new URL(`/${side}/market/${url.pathname.split('/').at(-1)}`, mockUrl);
  } else if (url.origin !== mockUrl.origin) {
    throw new Error('Parity denied a non-fixture outbound fetch');
  }
  return fetchOriginal(input instanceof Request ? new Request(target, input) : target, init);
};

// jose v6 uses fetch. Deny legacy sockets too so a changed adapter cannot escape.
const require = createRequire(import.meta.url);
for (const name of ['node:http', 'node:https']) {
  const module = require(name);
  for (const operation of ['request', 'get']) {
    module[operation] = () => { throw new Error('Parity denied legacy outbound HTTP'); };
  }
}
syncBuiltinESMExports();
