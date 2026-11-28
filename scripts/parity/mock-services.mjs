import { generateKeyPairSync, sign } from 'node:crypto';
import { createServer } from 'node:http';
import { allowedOid, clientId, esopRange, graphToken, issuer, stamp, workbookDump } from './fixtures.mjs';

const encode = (value) => Buffer.from(JSON.stringify(value)).toString('base64url');
const makeKey = (kid) => {
  const pair = generateKeyPairSync('rsa', { modulusLength: 2048 });
  return { ...pair, kid, jwk: { ...pair.publicKey.export({ format: 'jwk' }), kid, alg: 'RS256', use: 'sig' } };
};

export async function startMocks({ marketHoldMs = 5000 } = {}) {
  const keys = [makeKey('fixture-a'), makeKey('fixture-b')];
  let keyIndex = 0;
  const states = {};
  const held = new Set();
  const marketError = { error: 'synthetic market failure' };
  const json = (res, status, body) => {
    res.writeHead(status, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify(body));
  };
  const releaseMarket = () => {
    for (const entry of held) {
      clearTimeout(entry.timer);
      if (!entry.res.destroyed && !entry.res.writableEnded) json(entry.res, entry.status, marketError);
    }
    held.clear();
  };
  const reset = () => {
    releaseMarket();
    for (const side of ['node', 'rust']) states[side] = {
      sheets: { Sheet1: workbookDump().usedRange, ESOP: esopRange() },
      graphFault: null, marketFault: null, graphCalls: 0, writes: 0, unexpected: 0,
    };
  };
  reset();
  const server = createServer(async (req, res) => {
    try {
      const url = new URL(req.url, 'http://127.0.0.1');
      if (url.pathname === '/jwks') return json(res, 200, { keys: [keys[keyIndex].jwk] });
      const [, side, kind, ...rest] = url.pathname.split('/');
      const state = states[side];
      if (!state) return json(res, 404, { error: 'UNKNOWN_FIXTURE_SIDE' });
      if (kind === 'market') {
        const fault = state.marketFault;
        if (fault === 'timeout') return;
        const symbol = decodeURIComponent(rest.join('/'));
        if (fault) {
          if ((symbol === 'USDILS=X' ? 'fx' : 'stock') === fault.first) return json(res, fault.status, marketError);
          // Error text names the symbol, so the other quote is held until the API has answered.
          // Otherwise Promise.all/join would report whichever failure the scheduler delivers first.
          const entry = { res, status: fault.status };
          entry.timer = setTimeout(() => {
            held.delete(entry);
            state.unexpected++; // The API waited for the held quote instead of failing fast.
            if (!res.destroyed && !res.writableEnded) json(res, fault.status, marketError);
          }, marketHoldMs);
          held.add(entry);
          return;
        }
        return json(res, 200, { chart: { result: [{ meta: {
          regularMarketPrice: symbol === 'USDILS=X' ? 3.5 : 25, currency: symbol === 'USDILS=X' ? 'ILS' : 'USD',
        } }] } });
      }
      if (kind !== 'graph' || req.headers.authorization !== `Bearer ${graphToken}`) {
        state.unexpected++;
        return json(res, 400, { error: { code: 'FixtureRequestRejected', message: 'Unexpected synthetic request' } });
      }
      state.graphCalls++;
      if (state.graphFault === 'timeout') return;
      if (state.graphFault) {
        return json(res, state.graphFault, { error: { code: 'SyntheticGraphError', message: 'synthetic graph failure' } });
      }
      const path = decodeURIComponent(`/${rest.join('/')}`);
      if (req.method === 'GET' && path.startsWith('/shares/')) {
        return json(res, 200, {
          id: 'fixture-item', name: 'synthetic.xlsx', parentReference: { driveId: 'fixture-drive' },
          lastModifiedDateTime: stamp, webUrl: 'https://example.invalid/synthetic',
        });
      }
      const prefix = '/drives/fixture-drive/items/fixture-item/workbook/worksheets';
      if (path === prefix && req.method === 'GET') {
        return json(res, 200, { value: Object.keys(state.sheets).sort().map((name) => ({ id: name, name })) });
      }
      let body;
      if (req.method !== 'GET') {
        let raw = '';
        for await (const chunk of req) raw += chunk;
        body = JSON.parse(raw || '{}');
      }
      if (path === `${prefix}/add` && req.method === 'POST' && typeof body.name === 'string') {
        if (state.sheets[body.name]) return json(res, 409, { error: { code: 'AlreadyExists', message: 'Sheet exists' } });
        state.writes++;
        state.sheets[body.name] = { address: `${body.name}!A1:A1`, rowCount: 0, columnCount: 0, values: [] };
        return json(res, 201, { id: body.name, name: body.name });
      }
      const match = /^\/drives\/fixture-drive\/items\/fixture-item\/workbook\/worksheets\('(.+)'\)\/(.+)$/.exec(path);
      if (match) {
        const name = match[1].replaceAll("''", "'");
        const sheet = state.sheets[name];
        if (!sheet) return json(res, 404, { error: { code: 'ItemNotFound', message: 'Sheet absent' } });
        if (req.method === 'GET' && /^usedRange(?:\(valuesOnly=true\))?$/.test(match[2])) return json(res, 200, sheet);
        if (req.method === 'POST' && match[2] === 'usedRange/clear') {
          sheet.values = [];
          sheet.rowCount = 0;
          sheet.columnCount = 0;
          state.writes++;
          return json(res, 200, {});
        }
        const range = /^range\(address='([A-Z]+)(\d+)(?::[A-Z]+\d+)?'\)$/.exec(match[2]);
        if (range && req.method === 'PATCH' && Array.isArray(body.values)) {
          const column = [...range[1]].reduce((n, letter) => n * 26 + letter.charCodeAt(0) - 64, 0) - 1;
          const row = Number(range[2]) - 1;
          body.values.forEach((cells, i) => {
            sheet.values[row + i] ??= [];
            cells.forEach((value, j) => { sheet.values[row + i][column + j] = value; });
          });
          sheet.rowCount = sheet.values.length;
          sheet.columnCount = Math.max(...sheet.values.map((cells) => cells.length));
          if (body.numberFormat) sheet.lastNumberFormat = body.numberFormat;
          state.writes++;
          return json(res, 200, {});
        }
      }
      state.unexpected++;
      return json(res, 400, { error: { code: 'FixtureRouteMissing', message: 'Unexpected synthetic Graph route' } });
    } catch {
      // Deliberately never include incoming headers, bodies, URLs or exception messages.
      return json(res, 500, { error: 'FIXTURE_FAILURE' });
    }
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  const address = server.address();
  return {
    origin: `http://127.0.0.1:${address.port}`, states, reset, releaseMarket,
    fault(kind, value) {
      if (kind === 'market' && value !== null && value !== 'timeout' &&
          !(Number.isInteger(value?.status) && ['stock', 'fx'].includes(value?.first))) {
        throw new Error('Market failures must declare which quote fails first');
      }
      releaseMarket();
      for (const state of Object.values(states)) state[`${kind}Fault`] = value;
    },
    rotate() { keyIndex = 1; },
    token(overrides = {}) {
      const now = Math.floor(Date.now() / 1000);
      const payload = { iss: issuer, aud: `api://${clientId}`, exp: now + 3600, nbf: now - 60,
        iat: now - 60, ver: '2.0', scp: 'access', oid: allowedOid, ...overrides };
      const key = keys[keyIndex];
      const unsigned = `${encode({ alg: 'RS256', kid: key.kid, typ: 'JWT' })}.${encode(payload)}`;
      return `${unsigned}.${sign('RSA-SHA256', Buffer.from(unsigned), key.privateKey).toString('base64url')}`;
    },
    async close() {
      releaseMarket();
      server.closeAllConnections();
      await new Promise((resolve, reject) => server.close((err) => err ? reject(err) : resolve()));
    },
  };
}
