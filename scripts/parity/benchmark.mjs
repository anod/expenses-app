import { Agent, request as httpRequest } from 'node:http';
import { availableParallelism } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { compareResponses, readResponse } from './compare.mjs';
import { benchmarkPlan, benchmarkSizes } from './fixtures.mjs';
import { assertIsolated, backupDatabase } from './isolation.mjs';

// GET /api/account: minimal single-row DB read (per-request overhead).
// GET /api/ledger: DB list read that scales with the workload.
// GET /api/forecast: full forecast pipeline over the workload.
export const benchmarkEndpoints = ['/api/account', '/api/ledger', '/api/forecast'];
const sides = ['node', 'candidate'];

class BenchmarkError extends Error {
  constructor(result, reason) {
    super('Benchmark aborted');
    this.result = result;
    this.reason = reason;
  }
}

export function summarize(samples) {
  if (!Array.isArray(samples) || samples.length < 2 ||
      samples.some((value) => typeof value !== 'number' || !Number.isFinite(value) || value < 0)) {
    throw new Error('Invalid benchmark samples');
  }
  const sorted = [...samples].sort((a, b) => a - b);
  const mid = sorted.length >> 1;
  const round = (value) => Math.round(value * 1000) / 1000;
  return {
    samples: sorted.length,
    medianMs: round(sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2),
    p95Ms: round(sorted[Math.ceil(0.95 * sorted.length) - 1]), // nearest-rank
    minMs: round(sorted[0]),
    maxMs: round(sorted.at(-1)),
  };
}

// One keep-alive connection per implementation keeps client overhead small and symmetric.
export function loopbackClient(base) {
  const url = new URL(base);
  if (url.protocol !== 'http:' || url.hostname !== '127.0.0.1' || url.pathname !== '/' || url.username) {
    throw new Error('Benchmark targets must be harness-owned loopback servers');
  }
  const agent = new Agent({ keepAlive: true, maxSockets: 1 });
  return {
    get: (path) => new Promise((resolve, reject) => {
      const req = httpRequest({
        host: url.hostname, port: url.port, path, method: 'GET', agent,
        headers: { Accept: 'application/json' }, timeout: 30000,
      }, (res) => {
        const chunks = [];
        res.on('data', (chunk) => chunks.push(chunk));
        res.on('error', reject);
        res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks) }));
      });
      req.on('timeout', () => req.destroy(new Error('Benchmark request timed out')));
      req.on('error', reject);
      req.end();
    }),
    close: () => agent.destroy(),
  };
}

const toResponse = (raw) => new Response(raw.body, {
  status: raw.status,
  headers: Object.entries(raw.headers).map(([key, value]) => [key, Array.isArray(value) ? value.join(', ') : String(value)]),
});

// Strict parity check before any timing; returns the verified parsed bodies.
export async function verifyOutputs(path, node, candidate) {
  if (node.status !== 200 || candidate.status !== 200) throw new BenchmarkError('FAIL', 'status is not 200 before timing');
  let left;
  let right;
  try {
    left = await readResponse(toResponse(node));
    right = await readResponse(toResponse(candidate));
  } catch {
    throw new BenchmarkError('FAIL', 'response could not be parsed losslessly');
  }
  const mismatch = compareResponses(left, right, path);
  if (mismatch) throw new BenchmarkError('FAIL', `outputs differ before timing (${mismatch.kind})`);
  return left.body;
}

// Sequential rounds alternate which implementation goes first. Every sample,
// including warm-up, must be 200 and byte-identical to its verified response.
export async function measure(clients, path, expected, { warmup, samples }) {
  const timings = { node: [], candidate: [] };
  for (let round = 0; round < warmup + samples; round++) {
    for (const side of round % 2 ? [...sides].reverse() : sides) {
      const start = performance.now();
      const response = await clients[side].get(path);
      const elapsed = performance.now() - start;
      if (response.status !== 200 || !response.body.equals(expected[side])) {
        throw new BenchmarkError('FAIL', 'response changed during timing');
      }
      if (round >= warmup) timings[side].push(elapsed);
    }
  }
  return timings;
}

function datasetShape(path, body, counts) {
  if (path === '/api/ledger') {
    if (!Array.isArray(body) || body.length !== counts.ledger) throw new BenchmarkError('BLOCKED', 'seeded ledger size mismatch');
    return { rows: body.length };
  }
  if (path === '/api/forecast') {
    const charges = Array.isArray(body?.days) ? body.days.reduce((sum, day) => sum + day.charges.length, 0) : 0;
    if (!charges || body.cards.length !== counts.cards || body.pots.length !== counts.pots) {
      throw new BenchmarkError('BLOCKED', 'synthetic forecast is not meaningful');
    }
    return { days: body.days.length, priorDays: body.priorDays.length, charges };
  }
  return {};
}

export async function runBenchmark(isolation, mocks, { warmup, samples, referenceSelfTest }) {
  const today = new Date().toISOString().slice(0, 10);
  const workloads = [];
  const failed = [];
  for (const size of Object.keys(benchmarkSizes)) {
    mocks.reset();
    const { counts, requests } = benchmarkPlan(size, today);
    const scenario = await isolation.prepare(`benchmark-${size}`, mocks, 'dump', { EXPENSES_GRAPH_WRITES: 'false' });
    const handles = {};
    const clients = {};
    try {
      // Seed once through the genuine Node handlers, then give each
      // implementation its own online-backup copy so outputs share IDs.
      const seed = await isolation.start(scenario, 'node');
      try {
        for (const [method, path, body] of requests) {
          const response = await fetch(new URL(path, seed.url), {
            method, redirect: 'error', signal: AbortSignal.timeout(30000),
            headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
          });
          await response.arrayBuffer();
          if (response.status !== 200) throw new BenchmarkError('BLOCKED', 'Node reference rejected synthetic seed');
        }
      } finally { await seed.stop(); }
      await assertIsolated(isolation.root, join(scenario.dir, 'rust'));
      await backupDatabase(join(scenario.dir, 'node', 'expenses.db'), join(scenario.dir, 'rust', 'expenses.db'));
      handles.node = await isolation.start(scenario, 'node');
      handles.candidate = await isolation.start(scenario, 'rust');
      for (const side of sides) clients[side] = loopbackClient(handles[side].url);
      for (const path of benchmarkEndpoints) {
        const workload = `${size}:GET ${path}`;
        try {
          const raw = { node: await clients.node.get(path), candidate: await clients.candidate.get(path) };
          const body = await verifyOutputs(path, raw.node, raw.candidate);
          const shape = datasetShape(path, body, counts);
          const timings = await measure(clients, path, { node: raw.node.body, candidate: raw.candidate.body }, { warmup, samples });
          const node = summarize(timings.node);
          const candidate = summarize(timings.candidate);
          workloads.push({
            workload, size, endpoint: `GET ${path}`, dataset: { ...counts, ...shape },
            responseBytes: { node: raw.node.body.length, candidate: raw.candidate.body.length },
            node, candidate,
            // Observational ratio only (>1 means the candidate median was lower). Not asserted.
            nodeMedianOverCandidateMedian: candidate.medianMs > 0 ? Math.round(node.medianMs / candidate.medianMs * 1000) / 1000 : null,
          });
        } catch (error) {
          if (!(error instanceof BenchmarkError)) throw error;
          failed.push({ workload, result: error.result, reason: error.reason });
        }
      }
    } catch (error) {
      // Never serialize bodies, values or exception text.
      failed.push({ workload: `${size}:*`, result: error instanceof BenchmarkError ? error.result : 'BLOCKED',
        reason: error instanceof BenchmarkError ? error.reason : 'workload setup failed' });
    } finally {
      for (const client of Object.values(clients)) client.close();
      await Promise.all(Object.values(handles).map((handle) => handle.stop()));
    }
  }
  if (new Date().toISOString().slice(0, 10) !== today) {
    failed.push({ workload: '*', result: 'BLOCKED', reason: 'UTC date changed during run; rerun' });
  }
  const result = failed.some((entry) => entry.result === 'BLOCKED') ? 'BLOCKED' : failed.length ? 'FAIL' : 'MEASURED';
  return {
    mode: referenceSelfTest ? 'REFERENCE_SELF_TEST_NOT_SPEEDUP_CLAIM' : 'SYNTHETIC_HTTP_BENCHMARK',
    result,
    candidateEngine: referenceSelfTest ? 'node (independent reference instance)' : 'rust (PARITY_RUST_BINARY)',
    note: 'Observational loopback timings on synthetic data. No thresholds are asserted; compare runs only on the same host, build and load.',
    method: {
      order: 'sequential; each round requests both implementations, alternating which goes first',
      warmupRounds: warmup, measuredRounds: samples,
      transport: 'HTTP/1.1 keep-alive over 127.0.0.1, one connection per implementation',
      timing: 'request start until full response body received (performance.now)',
      verification: 'status 200 and strict output equivalence before timing; every sample byte-identical to the verified response',
      statistics: 'median; p95 by nearest rank',
    },
    host: { node: process.version, platform: process.platform, arch: process.arch, availableParallelism: availableParallelism() },
    workloads,
    failed,
  };
}
