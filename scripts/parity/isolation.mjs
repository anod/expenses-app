import { spawn } from 'node:child_process';
import { createRequire } from 'node:module';
import { createServer } from 'node:net';
import { cp, mkdir, mkdtemp, readFile, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { dirname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import { tmpdir } from 'node:os';
import { setTimeout as delay } from 'node:timers/promises';
import { allowedOid, clientId, origin, tenantId, workbookDump } from './fixtures.mjs';
import { repoRoot } from './inventory.mjs';

const database = () => createRequire(join(repoRoot, 'apps', 'api', 'package.json'))('better-sqlite3');

export async function backupDatabase(source, destination) {
  if (resolve(source) === resolve(destination)) throw new Error('Backup destination must differ from source');
  const Database = database();
  const db = new Database(source, { readonly: true, fileMustExist: true });
  try { await db.backup(destination); } finally { db.close(); }
}

export function databaseState(path) {
  const Database = database();
  const db = new Database(path, { readonly: true, fileMustExist: true });
  try {
    const schema = db.prepare("SELECT type, name, tbl_name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name").all();
    const rows = Object.fromEntries(schema.filter((entry) => entry.type === 'table').map(({ name }) => {
      const values = db.prepare(`SELECT * FROM "${name.replaceAll('"', '""')}"`).all();
      // Migration application time is metadata, not a financial or user timestamp.
      if (name === 'schema_migrations') for (const value of values) {
        if (typeof value.applied_at !== 'string' || !Number.isFinite(Date.parse(value.applied_at))) {
          throw new Error('Invalid migration application time');
        }
        value.applied_at = '<migration-time>';
      }
      return [name, values];
    }));
    return { schema, rows };
  } finally { db.close(); }
}

async function freePort() {
  const server = createServer();
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  const port = server.address().port;
  await new Promise((resolve, reject) => server.close((err) => err ? reject(err) : resolve()));
  return port;
}

export async function assertIsolated(root, target) {
  const marker = JSON.parse(await readFile(join(root, '.parity-isolation.json'), 'utf8'));
  const rootPath = await realpath(root);
  const targetPath = await realpath(target);
  const rel = relative(rootPath, targetPath);
  if (marker.kind !== 'expenses-parity-v1' || !rel || isAbsolute(rel) || rel === '..' || rel.startsWith(`..${sep}`)) {
    throw new Error('Write target is not inside a disposable parity workspace');
  }
}

export async function createIsolation({ rustBinary, referenceSelfTest = false, snapshot } = {}) {
  if (!referenceSelfTest && (!rustBinary || !isAbsolute(rustBinary))) {
    throw new Error('PARITY_RUST_BINARY must be an absolute built binary path');
  }
  const root = await mkdtemp(join(tmpdir(), 'expenses-parity-'));
  const processes = new Set();
  const isolated = {
    root,
    async close() {
      const results = await Promise.allSettled([...processes].map((process) => process.stop()));
      const failure = results.find((result) => result.status === 'rejected');
      if (failure) throw failure.reason; // Never delete files under a still-running child.
      const marker = JSON.parse(await readFile(join(root, '.parity-isolation.json'), 'utf8'));
      if (marker.kind !== 'expenses-parity-v1') throw new Error('Refusing unmarked temporary-directory cleanup');
      await rm(root, { recursive: true });
    },
    async prepare(name, mock, source = 'dump', extra = {}) {
      const dir = join(root, name);
      await mkdir(dir);
      for (const side of ['node', 'rust']) {
        await mkdir(join(dir, side));
        if (snapshot) await backupDatabase(join(root, 'snapshot.db'), join(dir, side, 'expenses.db'));
      }
      return { dir, mock, source, extra };
    },
    async start(scenario, side, { engine = side, dbSide = side } = {}) {
      const dataDir = join(scenario.dir, dbSide);
      await assertIsolated(root, dataDir);
      const port = await freePort();
      const nodeEngine = engine === 'node' || referenceSelfTest;
      const mockSide = side;
      const env = {
        ...Object.fromEntries(['PATH', 'Path', 'SystemRoot', 'TEMP', 'TMP', 'HOME'].filter((key) => process.env[key]).map((key) => [key, process.env[key]])),
        NODE_ENV: 'test', LOG_LEVEL: 'fatal', TZ: 'UTC', PORT: String(port),
        DB_PATH: join(dataDir, 'expenses.db'), DUMPS_DIR: join(root, 'dumps'),
        CORS_ORIGIN: origin, EXPENSES_SOURCE: scenario.source, SERVE_SPA: 'true',
        SPA_DIR: join(root, 'spa'), REQUIRE_AUTH: 'false', MICROSOFT_CLIENT_ID: clientId,
        MICROSOFT_TENANT_ID: tenantId, ALLOWED_OIDS: allowedOid,
        MICROSOFT_AUTHORITY: 'https://login.microsoftonline.com/consumers',
        GRAPH_SCOPES: 'Files.ReadWrite,User.Read', API_AUDIENCE: `api://${clientId}`,
        ONEDRIVE_WORKBOOK_URL: 'https://example.invalid/synthetic-workbook',
        ESOP_WORKBOOK_URL: 'https://example.invalid/synthetic-esop',
        WORKSHEET_NAME: 'Sheet1', ESOP_WORKSHEET_NAME: 'ESOP',
        GRAPH_BASE_URL: `${scenario.mock.origin}/${mockSide}/graph`, GRAPH_TIMEOUT_MS: '200',
        EXPENSES_GRAPH_WRITES: 'true',
        EXPENSES_JWKS_URL: `${scenario.mock.origin}/jwks`,
        EXPENSES_MARKET_DATA_BASE_URL: `${scenario.mock.origin}/${mockSide}/market`,
        ...scenario.extra,
        PARITY_ROOT: root, PARITY_MOCK_ORIGIN: `${scenario.mock.origin}/`, PARITY_MOCK_SIDE: mockSide,
      };
      const command = nodeEngine ? process.execPath : join(root, 'bin', process.platform === 'win32' ? 'expenses-api.exe' : 'expenses-api');
      const args = nodeEngine ? [
        '--import', join(repoRoot, 'scripts', 'parity', 'node-preload.mjs'),
        join(root, 'apps', 'api', 'dist', 'server.js'),
      ] : [];
      const child = spawn(command, args, { cwd: root, env, stdio: 'ignore', windowsHide: true });
      let exited = false;
      let spawnFailed = false;
      child.once('error', () => { exited = true; spawnFailed = true; });
      const closed = new Promise((resolve) => child.once('close', () => { exited = true; resolve(); }));
      const handle = {
        url: `http://127.0.0.1:${port}`, env, dataDir,
        async stop() {
          if (!exited) child.kill('SIGTERM');
          await Promise.race([closed, delay(6500)]);
          if (!exited) { child.kill('SIGKILL'); await Promise.race([closed, delay(2000)]); }
          if (!exited) throw new Error('Could not stop isolated server');
          processes.delete(handle);
        },
      };
      processes.add(handle);
      for (let i = 0; i < 100; i++) {
        if (exited) throw new Error(spawnFailed ? 'Isolated server spawn failed' : 'Isolated server exited before readiness');
        try {
          const response = await fetch(`${handle.url}/healthz`, { redirect: 'error', signal: AbortSignal.timeout(250) });
          if (response.ok && !exited) return handle;
        } catch { /* Readiness retries end in the explicit failure below. */ }
        await delay(50);
      }
      throw new Error('Isolated server readiness timed out');
    },
  };
  try {
    await writeFile(join(root, '.parity-isolation.json'), JSON.stringify({ kind: 'expenses-parity-v1' }));
    await writeFile(join(root, 'package-lock.json'), '{}');
    await writeFile(join(root, 'package.json'), '{"type":"module"}');
    await mkdir(join(root, 'apps', 'api'), { recursive: true });
    await cp(join(repoRoot, 'apps', 'api', 'dist'), join(root, 'apps', 'api', 'dist'), { recursive: true });
    await cp(join(repoRoot, 'apps', 'api', 'migrations'), join(root, 'apps', 'api', 'migrations'), { recursive: true });
    await symlink(join(repoRoot, 'node_modules'), join(root, 'node_modules'), process.platform === 'win32' ? 'junction' : 'dir');
    await mkdir(join(root, 'dumps'));
    await mkdir(join(root, 'empty-dumps'));
    await mkdir(join(root, 'invalid-dumps'));
    await writeFile(join(root, 'dumps', 'dump-synthetic.json'), JSON.stringify(workbookDump()));
    await writeFile(join(root, 'invalid-dumps', 'dump-synthetic.json'), '{invalid');
    await mkdir(join(root, 'spa'));
    for (const [file, content] of Object.entries({
      'index.html': '<!doctype html><title>Synthetic parity SPA</title>',
      'main-ABC123.js': 'console.log("synthetic");',
      'ngsw-worker.js': '// synthetic worker',
      'ngsw.json': '{}', 'manifest.webmanifest': '{"name":"Synthetic"}',
    })) await writeFile(join(root, 'spa', file), content);
    if (!referenceSelfTest) {
      await mkdir(join(root, 'bin'));
      await cp(rustBinary, join(root, 'bin', process.platform === 'win32' ? 'expenses-api.exe' : 'expenses-api'));
    }
    if (snapshot) await backupDatabase(await realpath(snapshot), join(root, 'snapshot.db'));
    return isolated;
  } catch (err) {
    await isolated.close();
    throw err;
  }
}
