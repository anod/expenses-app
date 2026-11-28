import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { spawn } from 'node:child_process';
import { createRequire } from 'node:module';
import { mkdtemp, mkdir, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { assertReadOnlyRequest, compareResponses, difference, IdMap, readResponse } from './compare.mjs';
import { assertIsolated, backupDatabase } from './isolation.mjs';
import { coverageReport, endpoints, repoRoot, requiredGates, verifyInventory } from './inventory.mjs';
import { graphToken, benchmarkPlan, benchmarkSizes } from './fixtures.mjs';
import { startMocks } from './mock-services.mjs';
import { loopbackClient, measure, summarize, verifyOutputs } from './benchmark.mjs';

test('strict numbers, nullability, types and array order expose regressions', () => {
  for (const [left, right] of [
    [0.1 + 0.2, 0.3], [1, '1'], [-0, 0], [Number.NaN, Number.NaN],
    [{ value: null }, {}], [[1, 2], [2, 1]], [Infinity, Infinity], [[], {}],
  ]) assert.ok(difference(left, right));
  assert.equal(difference({ b: 2, a: 1 }, { a: 1, b: 2 }), null);
});

test('only declared clock fields normalize and preserve shape/type', () => {
  const response = (body) => ({ status: 200, headers: {}, body });
  assert.equal(compareResponses(response({ uptime: 1 }), response({ uptime: 2 }), '/healthz'), null);
  assert.ok(compareResponses(response({ uptime: 1 }), response({}), '/healthz'));
  assert.throws(() => compareResponses(response({ uptime: '1' }), response({ uptime: 2 }), '/healthz'));
  assert.ok(compareResponses(response({ date: '2026-01-01', amount: 1 }), response({ date: '2026-01-02', amount: 1 }), '/api/forecast'));
  assert.ok(compareResponses(response({ fetchedAt: '2026-01-01' }), response({ fetchedAt: '2026-01-02' }), '/api/settings'));
});

test('generated IDs require explicit bijective capture and preserve references', () => {
  const ids = new IdMap();
  const node = randomUUID();
  const rust = randomUUID();
  ids.capture('template', node, rust);
  assert.equal(difference(
    ids.canonical({ id: node, occurrenceKey: `${node}@2026-01-01`, channel: `cc:${node}` }, 'node'),
    ids.canonical({ id: rust, occurrenceKey: `${rust}@2026-01-01`, channel: `cc:${rust}` }, 'rust'),
  ), null);
  assert.throws(() => ids.capture('duplicate', node, randomUUID()));
  assert.throws(() => ids.capture('template', randomUUID(), randomUUID()));
  assert.throws(() => ids.capture('bad', 'constant', randomUUID()));
  assert.throws(() => ids.capture('bad-type', [randomUUID()], randomUUID()));
  assert.ok(difference(ids.canonical({ id: randomUUID() }, 'node'), ids.canonical({ id: randomUUID() }, 'rust')));
});

test('read-only mode rejects writes, Graph routes, credentials and insecure remote targets', () => {
  for (const [base, path, method] of [
    ['http://127.0.0.1:4000', '/api/demo', 'POST'],
    ['https://example.invalid', '/api/backup/excel', 'GET'],
    ['https://example.invalid', '/api/esop/market', 'GET'],
    ['https://user:secret@example.invalid', '/healthz', 'GET'],
    ['http://example.invalid', '/healthz', 'GET'],
    ['https://example.invalid/base', '/healthz', 'GET'],
    ['https://example.invalid', '//elsewhere.invalid', 'GET'],
    ['https://example.invalid', '/api/account?write=true', 'GET'],
  ]) assert.throws(() => assertReadOnlyRequest(base, path, method));
  assert.equal(assertReadOnlyRequest('https://example.invalid', '/api/account', 'GET').pathname, '/api/account');
});

test('content type, cache/auth headers and empty HEAD bodies are checked', async () => {
  const left = await readResponse(new Response('{"amount":1}', {
    headers: { 'Content-Type': 'application/json; charset=utf-8', 'Cache-Control': 'no-cache, no-store' },
  }));
  const right = await readResponse(new Response('{"amount":1}', {
    headers: { 'Content-Type': 'application/json;charset=utf-8', 'Cache-Control': 'no-store,no-cache' },
  }));
  assert.equal(compareResponses(left, right, '/api/account'), null);
  right.headers['www-authenticate'] = 'Bearer';
  assert.ok(compareResponses(left, right, '/api/account'));
  await assert.rejects(readResponse(new Response('unexpected'), 'HEAD'));
  await assert.rejects(readResponse(new Response('{"amount":9007199254740993}', { headers: { 'Content-Type': 'application/json' } })));
});

test('inventory matches every source route and skipped gates cannot turn green', async () => {
  assert.equal((await verifyInventory()).length, endpoints.length);
  assert.equal(coverageReport(new Set()).result, 'BLOCKED');
  const all = new Set(requiredGates());
  assert.equal(coverageReport(all).result, 'PASS');
  all.delete('POST /api/backup/excel :: graph-write');
  assert.equal(coverageReport(all).result, 'BLOCKED');
  assert.equal(coverageReport(new Set(requiredGates()), [{ case: 'mismatch' }]).result, 'FAIL');
  assert.throws(() => coverageReport(new Set(['invented gate'])));
});

test('source inventory drift fails closed', async () => {
  const root = await mkdtemp(join(tmpdir(), 'expenses-inventory-test-'));
  try {
    const dir = join(root, 'apps', 'api', 'src');
    await mkdir(dir, { recursive: true });
    await writeFile(join(dir, 'server.ts'), "app.post('/api/new-write', handler);");
    await assert.rejects(verifyInventory(root), /inventory drift/);
    await writeFile(join(dir, 'server.ts'), 'app.post(dynamicPath, handler);');
    await assert.rejects(verifyInventory(root), /Uninventoried/);
    await writeFile(join(dir, 'server.ts'), "app.route('/new').post(handler);");
    await assert.rejects(verifyInventory(root), /Uninventoried/);
    await writeFile(join(dir, 'server.ts'), "app['post']('/new', handler);");
    await assert.rejects(verifyInventory(root), /Uninventoried/);
  } finally { await rm(root, { recursive: true }); }
});

test('write isolation rejects unmarked paths and symlink escapes', async () => {
  const root = await mkdtemp(join(tmpdir(), 'expenses-isolation-test-'));
  const outside = await mkdtemp(join(tmpdir(), 'expenses-outside-test-'));
  try {
    await mkdir(join(root, 'data'));
    await assert.rejects(assertIsolated(root, join(root, 'data')));
    await writeFile(join(root, '.parity-isolation.json'), '{"kind":"expenses-parity-v1"}');
    await assertIsolated(root, join(root, 'data'));
    await assert.rejects(assertIsolated(root, root));
    await assert.rejects(assertIsolated(root, outside));
    await symlink(outside, join(root, 'escape'), process.platform === 'win32' ? 'junction' : 'dir');
    await assert.rejects(assertIsolated(root, join(root, 'escape')));
  } finally {
    await rm(root, { recursive: true });
    await rm(outside, { recursive: true });
  }
});

test('mock writes affect only their own workbook; unsupported paths never succeed', async () => {
  const mocks = await startMocks();
  try {
    const path = "/graph/drives/fixture-drive/items/fixture-item/workbook/worksheets('ESOP')/range(address='D4:D5')";
    const response = await fetch(`${mocks.origin}/node${path}`, {
      method: 'PATCH', headers: { Authorization: `Bearer ${graphToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ values: [[4], [40]] }),
    });

    assert.equal(response.status, 200);
    assert.equal(mocks.states.node.sheets.ESOP.values[3][3], 4);
    assert.equal(mocks.states.rust.sheets.ESOP.values[3][3], 3.5);
    assert.equal((await fetch(`${mocks.origin}/node/graph/unknown`, { headers: { Authorization: `Bearer ${graphToken}` } })).status, 400);
    assert.equal(mocks.states.node.unexpected, 1);
    mocks.fault('graph', 403);
    assert.equal((await fetch(`${mocks.origin}/rust${path}`, { headers: { Authorization: `Bearer ${graphToken}` } })).status, 403);
  } finally { await mocks.close(); }
});

test('market failures are ordered so the reported symbol never depends on scheduling', async () => {
  const mocks = await startMocks({ marketHoldMs: 200 });
  const quote = (side, symbol) => fetch(`${mocks.origin}/${side}/market/${encodeURIComponent(symbol)}`)
    .then((response) => ({ symbol, status: response.status }));
  try {
    assert.throws(() => mocks.fault('market', 500));
    assert.throws(() => mocks.fault('market', { status: 500, first: 'either' }));
    for (const [first, fast, slow] of [['stock', 'MSFT', 'USDILS=X'], ['fx', 'USDILS=X', 'MSFT']]) {
      mocks.fault('market', { status: 500, first });
      const held = quote('node', slow);
      const settled = await Promise.race([quote('node', fast), held.then(() => 'held-answered')]);
      assert.deepEqual(settled, { symbol: fast, status: 500 });
      assert.equal(await Promise.race([held.then(() => 'held-answered'), delay(50, 'held')]), 'held');
      mocks.releaseMarket();
      assert.deepEqual(await held, { symbol: slow, status: 500 });
    }
    assert.equal(mocks.states.node.unexpected, 0);
    const slow = await quote('rust', 'MSFT');
    assert.equal(slow.status, 500);
    assert.equal(mocks.states.rust.unexpected, 1);
  } finally { await mocks.close(); }
});

test('online snapshot includes committed WAL data without mutating its source', async () => {
  const Database = createRequire(join(repoRoot, 'apps', 'api', 'package.json'))('better-sqlite3');
  const root = await mkdtemp(join(tmpdir(), 'expenses-backup-test-'));
  const source = join(root, 'source.db');
  const target = join(root, 'snapshot.db');
  const db = new Database(source);
  try {
    db.pragma('journal_mode = WAL');
    db.pragma('wal_autocheckpoint = 0');
    db.exec('CREATE TABLE synthetic (value INTEGER); INSERT INTO synthetic VALUES (123)');
    await backupDatabase(source, target);
    const copy = new Database(target, { readonly: true, fileMustExist: true });
    try { assert.deepEqual(copy.prepare('SELECT value FROM synthetic').all(), [{ value: 123 }]); } finally { copy.close(); }
    assert.deepEqual(db.prepare('SELECT value FROM synthetic').all(), [{ value: 123 }]);
    await assert.rejects(backupDatabase(source, source));
  } finally { db.close(); await rm(root, { recursive: true }); }
});

test('test-only preload refuses real outbound fetches and unisolated activation', async () => {
  const root = await mkdtemp(join(tmpdir(), 'expenses-preload-test-'));
  const preload = join(repoRoot, 'scripts', 'parity', 'node-preload.mjs');
  const run = (env, source) => new Promise((resolve, reject) => {
    const child = spawn(process.execPath, ['--import', preload, '--input-type=module', '-e', source], {
      env, stdio: 'ignore', windowsHide: true,
    });
    child.once('error', reject);
    child.once('close', resolve);
  });
  try {
    await mkdir(join(root, 'data'));
    await writeFile(join(root, '.parity-isolation.json'), '{"kind":"expenses-parity-v1"}');
    const env = {
      NODE_ENV: 'test', PARITY_ROOT: root, DB_PATH: join(root, 'data', 'expenses.db'),
      PARITY_MOCK_ORIGIN: 'http://127.0.0.1:1/', PARITY_MOCK_SIDE: 'node',
      ...(process.env.SystemRoot ? { SystemRoot: process.env.SystemRoot } : {}),
    };
    assert.equal(await run(env, 'try { await fetch("https://example.invalid/private"); process.exit(1); } catch { process.exit(0); }'), 0);
    assert.notEqual(await run({ ...env, NODE_ENV: 'production' }, 'process.exit(0)'), 0);
    assert.notEqual(await run({ ...env, PARITY_MOCK_ORIGIN: 'https://example.invalid/' }, 'process.exit(0)'), 0);
  } finally { await rm(root, { recursive: true }); }
});

test('benchmark statistics use exact median and nearest-rank p95', () => {
  const samples = Array.from({ length: 20 }, (_, i) => 20 - i);
  assert.deepEqual(summarize(samples), { samples: 20, medianMs: 10.5, p95Ms: 19, minMs: 1, maxMs: 20 });
  assert.equal(summarize([3, 1, 2]).medianMs, 2);
  for (const bad of [[1], [1, Number.NaN], [1, -1], [1, '2']]) assert.throws(() => summarize(bad));
});

test('benchmark datasets are deterministic, valid and reference only created entities', () => {
  assert.throws(() => benchmarkPlan('small', '2026-02-30'));
  assert.throws(() => benchmarkPlan('unknown', '2026-03-01'));
  for (const size of Object.keys(benchmarkSizes)) {
    const plan = benchmarkPlan(size, '2026-03-01');
    assert.deepEqual(plan, benchmarkPlan(size, '2026-03-01'));
    const bodies = plan.requests.map(([, , body]) => body);
    const created = (path) => plan.requests.filter(([, p]) => p === path).map(([, , body]) => body.id);
    const cards = new Set(created('/api/cards'));
    const pots = new Set(created('/api/pots'));
    assert.equal(cards.size, plan.counts.cards);
    assert.equal(pots.size, plan.counts.pots);
    assert.equal(created('/api/ledger').length, plan.counts.ledger);
    for (const body of bodies) {
      for (const key of ['asOf', 'date', 'startDate', 'endDate']) if (body[key]) {
        assert.equal(new Date(`${body[key]}T00:00:00Z`).toISOString().slice(0, 10), body[key]);
        if (key === 'asOf') assert.ok(body[key] <= '2026-03-01');
      }
      for (const key of ['amount', 'currentDebit', 'balance', 'fullPrice']) if (key in body) {
        assert.ok(Number.isFinite(body[key]) && Object.is(Math.round(body[key] * 100) / 100, body[key]));
      }
      const [kind, ref] = body.channel?.split(':') ?? [];
      if (kind === 'cc') assert.ok(cards.has(ref));
      if (kind === 'savings') assert.ok(pots.has(ref));
    }
  }
});

test('benchmark refuses to time mismatched, failing or drifting responses', async () => {
  const json = (body, status = 200) => ({
    status, headers: { 'content-type': 'application/json; charset=utf-8' }, body: Buffer.from(JSON.stringify(body)),
  });
  assert.deepEqual(await verifyOutputs('/api/forecast', json({ a: 1, b: [0.3] }), json({ b: [0.3], a: 1 })), { a: 1, b: [0.3] });
  await assert.rejects(verifyOutputs('/api/forecast', json({ b: [0.1 + 0.2] }), json({ b: [0.3] })), (error) => error.result === 'FAIL');
  await assert.rejects(verifyOutputs('/api/forecast', json({ error: 'x' }, 500), json({ error: 'x' }, 500)), (error) => error.result === 'FAIL');

  const order = [];
  const client = (side, drift) => {
    let calls = 0;
    return { get: async () => { order.push(side); return ++calls === drift ? json({ changed: true }) : json({ ok: true }); } };
  };
  const expected = { node: json({ ok: true }).body, candidate: json({ ok: true }).body };
  const timings = await measure({ node: client('node'), candidate: client('candidate') }, '/api/forecast', expected, { warmup: 2, samples: 5 });
  assert.equal(timings.node.length, 5);
  assert.equal(timings.candidate.length, 5);
  assert.deepEqual(order.slice(0, 4), ['node', 'candidate', 'candidate', 'node']);
  await assert.rejects(measure({ node: client('node'), candidate: client('candidate', 2) }, '/api/forecast', expected,
    { warmup: 1, samples: 5 }), (error) => error.result === 'FAIL');
  for (const base of ['http://example.invalid:4000', 'https://127.0.0.1:4000', 'http://user@127.0.0.1:4000', 'http://127.0.0.1:4000/api']) {
    assert.throws(() => loopbackClient(base));
  }
});
