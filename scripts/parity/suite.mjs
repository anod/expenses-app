import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { compareResponses, difference, IdMap, readResponse } from './compare.mjs';
import { coverageReport, endpoints } from './inventory.mjs';
import { databaseState } from './isolation.mjs';
import { graphToken, inputs, origin, statePaths } from './fixtures.mjs';

const entryFor = (method, path) => endpoints.find((entry) => entry.method === method && entry.path === path);
const gate = (method, path, name) => `${method} ${path} :: ${name}`;
const global = (name) => `GLOBAL :: ${name}`;

export async function runSuite(isolation, mocks) {
  const passed = new Set();
  const failed = [];
  const today = new Date().toISOString().slice(0, 10);
  const data = inputs(today);
  let serial = 0;
  const attempt = async (name, gates, operation) => {
    try {
      await operation();
      for (const key of gates) passed.add(key);
      return true;
    } catch (error) {
      // Never serialize response bodies, values, auth material, URLs or exception messages.
      failed.push({ case: name, reason: error?.parityReason ?? 'request or fixture operation failed' });
      return false;
    }
  };
  const assert = (value, reason = 'state or fixture assertion failed') => {
    if (!value) {
      const error = new Error('Parity assertion failed');
      error.parityReason = reason;
      throw error;
    }
  };
  const openPair = async (source = 'dump', extra = {}) => {
    mocks.reset();
    const scenario = await isolation.prepare(`scenario-${++serial}`, mocks, source, extra);
    const pair = { scenario, ids: new IdMap(), handles: {}, auth: extra.REQUIRE_AUTH === 'true' };
    // Avoid Promise.all startup races that can leave a sibling child unaccounted for.
    pair.handles.node = await isolation.start(scenario, 'node');
    pair.handles.rust = await isolation.start(scenario, 'rust');
    return pair;
  };
  const closePair = async (pair) => {
    await Promise.all(Object.values(pair.handles).map((handle) => handle.stop()));
  };
  const request = async (pair, method, path, { body, raw, headers = {}, auth = true, graph = true } = {}) => {
    return Promise.all(['node', 'rust'].map(async (side) => {
      const actualPath = typeof path === 'function' ? path(side) : path;
      const actualBody = typeof body === 'function' ? body(side) : body;
      const response = await fetch(new URL(actualPath, pair.handles[side].url), {
        method, redirect: 'error', signal: AbortSignal.timeout(25000),
        headers: {
          ...(pair.auth && auth ? { Authorization: `Bearer ${mocks.token()}` } : {}),
          ...(graph ? { 'X-MS-Graph-Token': graphToken } : {}),
          ...(actualBody !== undefined || raw !== undefined ? { 'Content-Type': 'application/json' } : {}),
          ...headers,
        },
        ...(raw !== undefined ? { body: raw } : actualBody !== undefined ? { body: JSON.stringify(actualBody) } : {}),
      });
      return readResponse(response, method);
    }));
  };
  const check = async (pair, method, path, options = {}) => {
    const [left, right] = await request(pair, method, path, options);
    assert(left.status === options.status && right.status === options.status,
      `status: expected ${options.status}; node ${left.status}; rust ${right.status}`);
    if (options.capture) pair.ids.capture(options.capture, left.body?.entity?.id, right.body?.entity?.id);
    const logicalPath = (typeof path === 'function' ? path('node') : path).split('?')[0];
    const mismatch = compareResponses(left, right, logicalPath, pair.ids);
    assert(!mismatch, `response mismatch (${mismatch?.kind ?? 'unknown'})`);
    return [left, right];
  };
  const state = async (pair) => {
    const values = [];
    for (const path of statePaths) values.push(await check(pair, 'GET', path, { status: 200 }));
    return values;
  };
  const mockState = (pair) => {
    const canonical = (side) => {
      const sheets = structuredClone(mocks.states[side].sheets);
      // Only the two written ESOP refresh cells are clock-dependent.
      for (const row of [3, 4]) {
        const value = sheets.ESOP.values[row][4];
        assert(typeof value === 'string' && Number.isFinite(Date.parse(value)));
        sheets.ESOP.values[row][4] = '<refresh-time>';
      }
      return pair.ids.canonical(sheets, side);
    };
    assert(mocks.states.node.unexpected === 0 && mocks.states.rust.unexpected === 0);
    assert(!difference(canonical('node'), canonical('rust')));
  };
  const perform = (pair, mode, method, template, path, options = {}, extra = []) => {
    const entry = entryFor(method, template);
    const names = [...new Set([mode, ...extra])].filter((name) => entry?.gates.includes(name));
    return attempt(`${serial}:${mode}:${method}:${template}:${options.case ?? ''}`,
      names.map((name) => gate(method, template, name)), async () => {
        await check(pair, method, path, options);
        if (!['GET', 'HEAD', 'OPTIONS'].includes(method) && options.verifyState !== false) await state(pair);
        mockState(pair);
      });
  };
  const entityPath = (pair, collection, label, suffix = '') =>
    (side) => `/api/${collection}/${encodeURIComponent(pair.ids.actual(label, side))}${suffix}`;

  async function exerciseMode(pair, mode) {
    const label = (name) => `${mode}-${name}`;
    for (const path of ['/healthz', '/api/config', '/api/demo', ...statePaths]) {
      await perform(pair, mode, 'GET', path, path, { status: 200 });
    }
    await perform(pair, mode, 'PATCH', '/api/settings', '/api/settings', { body: data.settings, status: 200 });
    await perform(pair, mode, 'PATCH', '/api/account', '/api/account', { body: data.account, status: 200 });
    await perform(pair, mode, 'PATCH', '/api/settings', '/api/settings', { body: data.budget, status: 200 }, ['budget']);
    await perform(pair, mode, 'PATCH', '/api/settings', '/api/settings', { body: { spendingBudget: null }, status: 200 });
    const collections = { cards: data.card, pots: data.pot, recurring: data.recurring, ledger: data.ledger };
    for (const [collection, input] of Object.entries(collections)) {
      const created = await perform(pair, mode, 'POST', `/api/${collection}`, `/api/${collection}`, {
        body: input, status: 200, capture: label(collection),
      }, ['random-id']);
      if (!created) continue;
      await perform(pair, mode, 'PATCH', `/api/${collection}/:id`, entityPath(pair, collection, label(collection)), {
        body: { ...input, ...(input.name ? { name: 'Updated synthetic name' } : { amount: -3.21 }) }, status: 200,
      });
    }
    await perform(pair, mode, 'POST', '/api/ledger/:id/clear', entityPath(pair, 'ledger', label('ledger'), '/clear'), { status: 200 });
    await perform(pair, mode, 'POST', '/api/recurring/:id/skips/:date',
      entityPath(pair, 'recurring', label('recurring'), `/skips/${today}`), { status: 200 });
    await perform(pair, mode, 'DELETE', '/api/recurring/:id/skips/:date',
      entityPath(pair, 'recurring', label('recurring'), `/skips/${today}`), { status: 200 });
    const virtual = (side) => `/api/ledger/${encodeURIComponent(`virtual:${pair.ids.actual(label('recurring'), side)}:${today}`)}/clear`;
    await perform(pair, mode, 'POST', '/api/ledger/:id/clear', virtual,
      { status: 200, capture: label('virtual') }, ['virtual']);
    await perform(pair, mode, 'POST', '/api/recurring/:id/skips/:date',
      entityPath(pair, 'recurring', label('recurring'), `/skips/${today}`), { status: 409 }, ['conflict']);
    for (const [collection] of Object.entries(collections)) {
      await perform(pair, mode, 'DELETE', `/api/${collection}/:id`, entityPath(pair, collection, label(collection)), { status: 200 });
      await perform(pair, mode, 'DELETE', `/api/${collection}/:id`, `/api/${collection}/synthetic-missing`, { status: 200 }, ['missing']);
    }
    for (const entry of endpoints.filter((entry) => entry.area === 'state' && entry.gates.includes('invalid'))) {
      const path = entry.path.replace(':id', 'synthetic-missing').replace(':date', 'invalid-date');
      const body = entry.path === '/api/settings' ? { horizonMonths: 0 } : {};
      await perform(pair, mode, entry.method, entry.path, path, { body, status: 400 }, ['invalid']);
    }
    for (const [path, body] of [
      ['/api/account', { ...data.account, asOf: '9999-12-31' }],
      ['/api/settings', { spendingBudget: { monthlyAllowance: 1, remaining: 1, asOf: '9999-12-31' } }],
    ]) await perform(pair, mode, 'PATCH', path, path, { body, status: 400 }, ['future']);
    for (const entry of endpoints.filter((entry) => entry.gates.includes('missing') && !entry.path.endsWith('/:id'))) {
      await perform(pair, mode, entry.method, entry.path, entry.path.replace(':id', 'synthetic-missing').replace(':date', today),
        { status: 404 }, ['missing']);
    }
    const graphMode = ['auth-valid', 'auth-disabled'].includes(mode);
    const demo = mode === 'demo';
    for (const path of ['/api/expenses', '/api/workbook/status']) {
      await perform(pair, mode, 'GET', path, path, { status: demo ? 409 : 200 }, graphMode ? ['graph-read'] : []);
    }
    for (const path of ['/api/esop', '/api/esop/status']) {
      await perform(pair, mode, 'GET', path, path, { status: demo || graphMode ? 200 : 501 }, graphMode ? ['graph-read'] : []);
    }
    await perform(pair, mode, 'GET', '/api/esop/market', '/api/esop/market', { status: 200 }, ['market-success']);
    for (const [path, body] of [
      ['/api/esop/market/update', {}],
      ['/api/esop/market-values/update', { usdNisRate: 3.75, currentPriceUsd: 30.25 }],
      ['/api/esop/settings/update', { lockDownDays: 365, incomeTaxRate: 0.25 }],
      ['/api/backup/excel', { targetSheet: 'SyntheticBackup', rawSheetName: 'SyntheticRaw' }],
    ]) {
      const status = path === '/api/backup/excel' ? demo ? 409 : graphMode ? 200 : 503 : demo || graphMode ? 200 : 501;
      const extra = graphMode ? ['graph-write'] : [];
      if (path === '/api/esop/market/update' && (demo || graphMode)) extra.push('market-success');
      const before = mocks.states.node.writes;
      await perform(pair, mode, 'POST', path, path, { body, status }, extra);
      if (graphMode && mocks.states.node.writes <= before) {
        passed.delete(gate('POST', path, 'graph-write'));
        failed.push({ case: `graph-write:${path}`, reason: 'no mocked workbook mutation observed' });
      }
    }
    for (const [method, path, body, query] of [
      ['GET', '/api/esop', undefined, '?usdNisRate=-1'],
      ['GET', '/api/esop/market', undefined, '?stockSymbol='],
      ['POST', '/api/esop/market/update', { stockSymbol: '' }, ''],
      ['POST', '/api/esop/market-values/update', {}, ''],
      ['POST', '/api/esop/settings/update', {}, ''],
      ...(graphMode ? [['POST', '/api/backup/excel', { mode: 'invalid' }, '']] : []),
    ]) await perform(pair, mode, method, path, path + query, { body, status: 400 }, ['invalid']);
  }

  const dump = await openPair();
  try {
    await exerciseMode(dump, 'dump');
    await perform(dump, 'dump', 'POST', '/api/demo', '/api/demo', { body: { enabled: false }, status: 200 });
    await perform(dump, 'dump', 'POST', '/api/demo', '/api/demo', { body: { enabled: 'yes' }, status: 400 }, ['invalid']);
    await perform(dump, 'dump', 'POST', '/api/demo', '/api/demo', {
      body: { enabled: true }, headers: { Origin: 'https://example.invalid' }, status: 403,
    }, ['origin-rejected']);
    const beforeDemo = await state(dump);
    await perform(dump, 'demo', 'POST', '/api/demo', '/api/demo', {
      body: { enabled: true }, headers: { Referer: `${origin}/settings` }, status: 200,
    }, ['referer-allowed']);
    await closePair(dump);
    dump.handles.node = await isolation.start(dump.scenario, 'node');
    dump.handles.rust = await isolation.start(dump.scenario, 'rust');
    await attempt('demo-restart', [gate('POST', '/api/demo', 'restart')], async () => {
      const response = await check(dump, 'GET', '/api/demo', { status: 200 });
      assert(response[0].body.enabled === true);
    });
    await exerciseMode(dump, 'demo');
    await check(dump, 'POST', '/api/demo', { body: { enabled: false }, status: 200 });
    await attempt('demo-real-db-isolation', [global('demo-isolation')], async () => {
      assert(!difference(beforeDemo, await state(dump)));
    });
    for (const entry of endpoints.filter((entry) => entry.method === 'GET')) {
      await attempt(`HEAD:${entry.path}`, [gate('HEAD', entry.path, 'head')], async () => {
        const [get] = await request(dump, 'GET', entry.path);
        await check(dump, 'HEAD', entry.path, { status: get.status });
      });
    }
    await attempt('preflight', [global('preflight')], () => check(dump, 'OPTIONS', '/api/cards', {
      headers: { Origin: origin, 'Access-Control-Request-Method': 'DELETE' }, status: 204,
    }));
    await attempt('api-no-cache', [global('api-no-cache')], () => check(dump, 'GET', '/api/account', {
      headers: { 'If-None-Match': '*', 'If-Modified-Since': 'Wed, 01 Jan 2099 00:00:00 GMT' }, status: 200,
    }));
    for (const [name, raw, status] of [['malformed-json', '{bad', 400], ['oversize-json', JSON.stringify({ value: 'x'.repeat(110000) }), 413]]) {
      await attempt(name, [global(name)], () => check(dump, 'PATCH', '/api/account', { raw, status }));
    }
    await attempt('api-not-found', [global('api-not-found')], () => check(dump, 'GET', '/api/synthetic-unknown', { status: 404 }));
    await attempt('spa-navigation', [global('spa-navigation')], () => check(dump, 'GET', '/forecast', { status: 200 }));
    await attempt('spa-assets', [global('spa-assets')], async () => {
      for (const path of ['/main-ABC123.js', '/ngsw-worker.js', '/ngsw.json', '/manifest.webmanifest']) {
        await check(dump, 'GET', path, { status: 200 });
      }
      await check(dump, 'GET', '/missing.js', { status: 404 });
    });
  } finally { await closePair(dump); }

  for (const [mode, dir, status] of [['dump-missing', 'empty-dumps', 503], ['dump-invalid', 'invalid-dumps', 500]]) {
    // Same absolute dump directory avoids normalizing meaningful error text.
    const pair = await openPair('dump', { DUMPS_DIR: join(isolation.root, dir) });
    try {
      for (const path of ['/api/expenses', '/api/workbook/status']) await perform(pair, mode, 'GET', path, path, { status });
    } finally { await closePair(pair); }
  }

  const graph = await openPair('graph', { REQUIRE_AUTH: 'true' });
  try {
    await perform(graph, 'graph', 'GET', '/api/config', '/api/config', { status: 200 });
    for (const entry of endpoints.filter((entry) => entry.gates.includes('auth-missing'))) {
      await perform(graph, 'auth-missing', entry.method, entry.path,
        entry.path.replace(':id', 'synthetic-missing').replace(':date', today),
        { status: 401, auth: false, verifyState: false });
    }
    const validToken = mocks.token();
    const [header, payload, signature] = validToken.split('.');
    const badSignature = `${header}.${payload}.${signature[0] === 'A' ? 'B' : 'A'}${signature.slice(1)}`;
    for (const [name, token, status] of [
      ['auth-invalid', 'not-a-jwt', 401],
      ['auth-invalid', badSignature, 401],
      ['auth-expired', mocks.token({ exp: 1 }), 401],
      ['auth-claims', mocks.token({ aud: 'wrong-audience' }), 401],
      ['auth-claims', mocks.token({ iss: 'https://example.invalid/wrong-issuer' }), 401],
      ['auth-claims', mocks.token({ nbf: 9999999999 }), 401],
      ['auth-claims', mocks.token({ scp: undefined }), 401],
      ['auth-claims', mocks.token({ scp: 'User.Read' }), 401],
      ['auth-claims', mocks.token({ ver: '1.0' }), 401],
      ['auth-allowlist', mocks.token({ oid: 'synthetic-denied' }), 403],
      ['auth-allowlist', mocks.token({ oid: undefined }), 403],
    ]) {
      const success = await attempt(name, [], () => check(graph, 'GET', '/api/account', {
        headers: { Authorization: `Bearer ${token}` }, status,
      }));
      if (success && !failed.some((failure) => failure.case === name)) passed.add(global(name));
      else passed.delete(global(name));
    }
    await exerciseMode(graph, 'auth-valid');
    mocks.rotate();
    // jose's default unknown-key cooldown is 30 seconds. A genuinely new key
    // must be accepted after that window, not by preloading both keys at startup.
    await delay(31000);
    await attempt('auth-jwks-rotation', [global('auth-rotation')], () =>
      check(graph, 'GET', '/api/account', { status: 200 }));
    for (const entry of endpoints.filter((entry) => entry.gates.includes('graph-token-missing'))) {
      const body = entry.path === '/api/esop/market-values/update' ? { usdNisRate: 3.5, currentPriceUsd: 20 } :
        entry.path === '/api/esop/settings/update' ? { lockDownDays: 365, incomeTaxRate: 0.25 } : {};
      await perform(graph, 'graph-token-missing', entry.method, entry.path, entry.path, {
        status: ['market-write', 'esop-write'].includes(entry.area) ? 401 : 400, graph: false,
        ...(entry.method === 'POST' ? { body } : {}),
      });
    }
    await check(graph, 'POST', '/api/demo', { body: { enabled: true }, status: 200, auth: false });
    await attempt('graph-demo-bypasses-bearer', [], () => check(graph, 'GET', '/api/account', { status: 200, auth: false, graph: false }));
    await check(graph, 'POST', '/api/demo', { body: { enabled: false }, status: 200 });
  } finally { await closePair(graph); }

  const publicGraph = await openPair('graph');
  try { await exerciseMode(publicGraph, 'auth-disabled'); } finally { await closePair(publicGraph); }
  const unconfigured = await openPair('graph', { ESOP_WORKBOOK_URL: '' });
  try {
    await attempt('esop-unconfigured', [global('esop-unconfigured')], async () => {
      for (const path of ['/api/esop', '/api/esop/status']) await check(unconfigured, 'GET', path, { status: 501 });
      for (const [path, body] of [
        ['/api/esop/market/update', {}],
        ['/api/esop/market-values/update', { usdNisRate: 3.5, currentPriceUsd: 20 }],
        ['/api/esop/settings/update', { lockDownDays: 365, incomeTaxRate: 0.25 }],
      ]) await check(unconfigured, 'POST', path, { body, status: 501 });
    });
  } finally { await closePair(unconfigured); }

  const graphErrorEntries = endpoints.filter((entry) => entry.gates.includes('graph-errors'));
  const graphErrorsPassed = new Map(graphErrorEntries.map((entry) => [entry.key, true]));
  for (const fault of [401, 403, 404, 429, 500, 'timeout']) {
    const pair = await openPair('graph', { REQUIRE_AUTH: 'true' });
    mocks.fault('graph', fault);
    try {
      for (const entry of graphErrorEntries) {
        const body = entry.path === '/api/esop/market-values/update' ? { usdNisRate: 3.5, currentPriceUsd: 20 } :
          entry.path === '/api/esop/settings/update' ? { lockDownDays: 365, incomeTaxRate: 0.25 } : {};
        const status = fault === 'timeout' ? 504 : fault >= 500 ? 502 : fault;
        const ok = await attempt(`graph-${fault}:${entry.key}`, [], async () => {
          const before = mocks.states.node.graphCalls;
          await check(pair, entry.method, entry.path, { status, ...(entry.method === 'POST' ? { body } : {}) });
          assert(mocks.states.node.graphCalls > before);
          assert(mocks.states.node.writes === 0 && mocks.states.rust.writes === 0);
        });
        graphErrorsPassed.set(entry.key, graphErrorsPassed.get(entry.key) && ok);
      }
    } finally { await closePair(pair); }
  }
  for (const [key, ok] of graphErrorsPassed) if (ok) passed.add(`${key} :: graph-errors`);

  // Both quote orders must pass. Timeout text names no symbol, so it needs no ordering.
  for (const faults of [[{ status: 500, first: 'stock' }, { status: 500, first: 'fx' }], ['timeout']]) {
    const pair = await openPair('graph', { REQUIRE_AUTH: 'true' });
    try {
      for (const fault of faults) {
        mocks.fault('market', fault);
        const timeout = fault === 'timeout';
        for (const [method, path] of [['GET', '/api/esop/market'], ['POST', '/api/esop/market/update']]) {
          await perform(pair, timeout ? 'market-timeout' : 'market-error', method, path, path, {
            status: timeout ? 504 : fault.status, case: timeout ? '' : `${fault.first}-fails-first`,
            ...(method === 'POST' ? { body: {} } : {}),
          });
          mocks.releaseMarket();
        }
      }
    } finally {
      mocks.releaseMarket();
      await closePair(pair);
    }
  }

  // Reopen Rust's actual DB with Node. No export/import or restoring a stale snapshot.
  const rollback = await openPair();
  try {
    await check(rollback, 'PATCH', '/api/account', { body: data.account, status: 200 });
    await check(rollback, 'PATCH', '/api/settings', { body: data.settings, status: 200 });
    const schemaBefore = databaseState(join(rollback.handles.node.dataDir, 'expenses.db')).schema;
    await perform(rollback, 'rollback', 'POST', '/api/cards', '/api/cards',
      { body: data.card, status: 200, capture: 'rollback-card' });
    await perform(rollback, 'rollback', 'POST', '/api/pots', '/api/pots',
      { body: data.pot, status: 200, capture: 'rollback-pot' });
    await perform(rollback, 'rollback', 'POST', '/api/recurring', '/api/recurring',
      { body: data.recurring, status: 200, capture: 'rollback-recurring' });
    await perform(rollback, 'rollback', 'POST', '/api/ledger', '/api/ledger',
      { body: data.ledger, status: 200, capture: 'rollback-ledger' });
    await check(rollback, 'PATCH', '/api/settings', { body: data.budget, status: 200 });
    const responsesBefore = await state(rollback);
    const dbPath = join(rollback.handles.rust.dataDir, 'expenses.db');
    await rollback.handles.rust.stop();
    const before = databaseState(dbPath);
    rollback.handles.rust = await isolation.start(rollback.scenario, 'rust', { engine: 'node', dbSide: 'rust' });
    await attempt('rollback-schema', [global('rollback-schema')], async () => {
      assert(!difference(schemaBefore, before.schema));
      assert(!difference(before.schema, databaseState(dbPath).schema));
    });
    await attempt('rollback-data', [global('rollback-data')], async () => {
      assert(!difference(before.rows, databaseState(dbPath).rows));
      assert(!difference(responsesBefore, await state(rollback)));
    });
  } finally { await closePair(rollback); }
  if (new Date().toISOString().slice(0, 10) !== today) {
    failed.push({ case: 'clock', reason: 'UTC date changed; rerun instead of normalizing financial dates' });
  }
  return coverageReport(passed, failed);
}
