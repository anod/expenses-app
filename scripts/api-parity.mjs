#!/usr/bin/env node
import { resolve } from 'node:path';
import { assertReadOnlyRequest, compareResponses, readOnlyPaths, readResponse } from './parity/compare.mjs';
import { runBenchmark } from './parity/benchmark.mjs';
import { coverageReport, verifyInventory } from './parity/inventory.mjs';
import { createIsolation } from './parity/isolation.mjs';
import { startMocks } from './parity/mock-services.mjs';
import { runSuite } from './parity/suite.mjs';

const [mode, ...args] = process.argv.slice(2);
const emit = (report) => console.log(JSON.stringify(report, null, 2));

async function main() {
  const inventory = await verifyInventory();
  if (mode === 'inventory' && args.length === 0) {
    emit({ endpoints: inventory, ...coverageReport(new Set()) });
    return 0; // Inventory generation is not a parity result.
  }
  if (mode === 'read-only' && args.length === 2) {
    const targets = args.map((base) => {
      assertReadOnlyRequest(base, '/healthz', 'GET');
      return base;
    });
    if (new URL(targets[0]).origin === new URL(targets[1]).origin) throw new Error('Read-only targets must differ');
    const failed = [];
    for (const path of readOnlyPaths) {
      try {
        const responses = await Promise.all(targets.map(async (base, index) => {
          // Optional operator-provided bearer values are memory-only, never captured or printed.
          const bearer = process.env[index === 0 ? 'PARITY_NODE_BEARER' : 'PARITY_RUST_BEARER'];
          return readResponse(await fetch(assertReadOnlyRequest(base, path, 'GET'), {
            method: 'GET', redirect: 'error', signal: AbortSignal.timeout(10000),
            headers: bearer ? { Authorization: `Bearer ${bearer}` } : {},
          }));
        }));
        if (responses.some((response) => response.status !== 200) || compareResponses(...responses, path)) {
          failed.push({ route: path, reason: 'status or response differs' });
        }
      } catch {
        failed.push({ route: path, reason: 'request or comparison failed' });
      }
    }
    emit({
      mode: 'READ_ONLY_OBSERVATION', result: failed.length ? 'FAIL' : 'MATCH',
      cutoverGate: 'BLOCKED: read-only observations never certify mutation/auth/Graph parity',
      compared: readOnlyPaths.length, failed,
    });
    return failed.length ? 1 : 0;
  }
  if (mode === 'benchmark') {
    const options = { referenceSelfTest: false, samples: 200, warmup: 30 };
    for (let i = 0; i < args.length; i++) {
      const flag = args[i];
      if (flag === '--reference-self-test') { options.referenceSelfTest = true; continue; }
      const key = { '--samples': 'samples', '--warmup': 'warmup' }[flag];
      const value = Number(args[++i]);
      const [min, max] = key === 'samples' ? [20, 5000] : [1, 1000];
      if (!key || !Number.isInteger(value) || value < min || value > max) {
        throw new Error('Usage: api-parity.mjs benchmark [--reference-self-test] [--samples 20..5000] [--warmup 1..1000]');
      }
      options[key] = value;
    }
    const isolation = await createIsolation({
      rustBinary: process.env.PARITY_RUST_BINARY ? resolve(process.env.PARITY_RUST_BINARY) : undefined,
      referenceSelfTest: options.referenceSelfTest,
    });
    let mocks;
    try {
      mocks = await startMocks();
      const report = await runBenchmark(isolation, mocks, options);
      emit(report);
      return report.result === 'MEASURED' ? 0 : report.result === 'FAIL' ? 1 : 2;
    } finally {
      try { await isolation.close(); } finally { if (mocks) await mocks.close(); }
    }
  }
  if (!['test', 'snapshot'].includes(mode) ||
      args.some((arg) => arg !== '--reference-self-test') || args.length > 1) {
    throw new Error('Usage: api-parity.mjs inventory | test [--reference-self-test] | snapshot | read-only NODE_ORIGIN RUST_ORIGIN | benchmark [--reference-self-test] [--samples N] [--warmup N]');
  }
  const referenceSelfTest = args.includes('--reference-self-test');
  if (mode === 'snapshot' && (referenceSelfTest || !process.env.PARITY_SNAPSHOT_DB)) {
    throw new Error('snapshot requires PARITY_SNAPSHOT_DB and a real Rust binary');
  }
  const isolation = await createIsolation({
    rustBinary: process.env.PARITY_RUST_BINARY ? resolve(process.env.PARITY_RUST_BINARY) : undefined,
    referenceSelfTest,
    snapshot: mode === 'snapshot' ? process.env.PARITY_SNAPSHOT_DB : undefined,
  });
  let mocks;
  try {
    mocks = await startMocks();
    const report = await runSuite(isolation, mocks);
    emit({
      mode: referenceSelfTest ? 'REFERENCE_SELF_TEST_NOT_RUST_PARITY' : mode === 'snapshot' ? 'ISOLATED_SNAPSHOT' : 'SYNTHETIC_DIFFERENTIAL',
      ...report,
    });
    return report.result === 'PASS' ? 0 : report.result === 'FAIL' ? 1 : 2;
  } finally {
    try { await isolation.close(); } finally { if (mocks) await mocks.close(); }
  }
}

main().then((code) => { process.exitCode = code; }).catch(() => {
  // Setup failures may include private filenames/config: do not serialize the exception.
  emit({ result: 'BLOCKED', reason: 'Setup, inventory, runtime or cleanup failed; check built API, dependencies, isolated binary path and documented CLI configuration. No parity approval.' });
  process.exitCode = 2;
});
