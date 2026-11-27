import { readdir, readFile } from 'node:fs/promises';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

export const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..');
const route = (method, path, area, extra = []) => ({
  key: `${method} ${path}`, method, path, area,
  auth: area === 'public' || area === 'demo' ? 'public' : 'Bearer when graph + REQUIRE_AUTH; bypassed in demo',
  demo: ['workbook', 'backup'].includes(area) ? '409 DEMO_MODE_ACTIVE' :
    area === 'state' ? 'isolated in-memory state' :
      ['market', 'market-write'].includes(area) ? 'Yahoo is still fetched; no Graph writes' :
        ['esop', 'esop-write'].includes(area) ? 'in-memory demo ESOP; no Graph' : 'public health/config/demo flag',
  dump: area === 'backup' ? '503 GRAPH_NOT_CONFIGURED' :
    ['esop', 'esop-write', 'market-write'].includes(area) ? '501 ESOP_NOT_CONFIGURED' :
      area === 'workbook' ? 'latest dump; 503 missing / 500 malformed' : 'local state or public/market response',
  graph: ['workbook', 'esop', 'backup'].includes(area) ? 'X-MS-Graph-Token middleware; 400 if missing' :
    ['esop-write', 'market-write'].includes(area) ? 'handler Graph token; 401 if missing (501 if unconfigured)' :
      area === 'market' ? 'Yahoo read, no Graph token' : 'no Graph token needed',
  gates: ['dump', 'demo', ...(
    area === 'public' || area === 'demo' ? [] : ['auth-missing', 'auth-valid', 'auth-disabled']
  ), ...extra],
});

// Gates describe observable behavior, not assertions that an implementation supports it.
export const endpoints = [
  route('GET', '/healthz', 'public'),
  route('GET', '/api/config', 'public', ['graph']),
  route('GET', '/api/demo', 'demo'),
  route('POST', '/api/demo', 'demo', ['invalid', 'origin-rejected', 'referer-allowed', 'restart']),
  route('GET', '/api/account', 'state'),
  route('PATCH', '/api/account', 'state', ['invalid', 'future']),
  ...['cards', 'pots', 'ledger', 'recurring'].flatMap((name) => [
    route('GET', `/api/${name}`, 'state'),
    route('POST', `/api/${name}`, 'state', ['invalid', 'random-id']),
    route('PATCH', `/api/${name}/:id`, 'state', ['invalid']),
    route('DELETE', `/api/${name}/:id`, 'state', ['missing']),
  ]),
  route('POST', '/api/ledger/:id/clear', 'state', ['missing', 'virtual']),
  route('POST', '/api/recurring/:id/skips/:date', 'state', ['invalid', 'missing', 'conflict']),
  route('DELETE', '/api/recurring/:id/skips/:date', 'state', ['invalid', 'missing']),
  route('GET', '/api/settings', 'state'),
  route('PATCH', '/api/settings', 'state', ['invalid', 'future', 'budget']),
  route('GET', '/api/forecast', 'state'),
  route('GET', '/api/expenses', 'workbook', ['graph-token-missing', 'graph-read', 'graph-errors', 'dump-missing', 'dump-invalid']),
  route('GET', '/api/workbook/status', 'workbook', ['graph-token-missing', 'graph-read', 'graph-errors', 'dump-missing', 'dump-invalid']),
  route('POST', '/api/backup/excel', 'backup', ['graph-token-missing', 'graph-write', 'graph-errors', 'invalid']),
  route('GET', '/api/esop', 'esop', ['graph-token-missing', 'graph-read', 'graph-errors', 'invalid']),
  route('GET', '/api/esop/status', 'esop', ['graph-token-missing', 'graph-read', 'graph-errors']),
  route('GET', '/api/esop/market', 'market', ['invalid', 'market-success', 'market-error', 'market-timeout']),
  route('POST', '/api/esop/market/update', 'market-write', ['graph-token-missing', 'graph-write', 'graph-errors', 'invalid', 'market-success', 'market-error', 'market-timeout']),
  route('POST', '/api/esop/market-values/update', 'esop-write', ['graph-token-missing', 'graph-write', 'graph-errors', 'invalid']),
  route('POST', '/api/esop/settings/update', 'esop-write', ['graph-token-missing', 'graph-write', 'graph-errors', 'invalid']),
];

export const globalGates = [
  'malformed-json', 'oversize-json', 'api-no-cache', 'preflight', 'api-not-found',
  'spa-navigation', 'spa-assets', 'auth-invalid', 'auth-expired', 'auth-claims',
  'auth-allowlist', 'auth-rotation', 'esop-unconfigured', 'rollback-schema', 'rollback-data', 'demo-isolation',
];

export const requiredGates = () => [
  ...endpoints.flatMap((entry) => [
    ...entry.gates.map((gate) => `${entry.key} :: ${gate}`),
    ...(entry.method === 'GET' ? [`HEAD ${entry.path} :: head`] : []),
  ]),
  ...globalGates.map((gate) => `GLOBAL :: ${gate}`),
];

const mounts = {
  'server.ts': '',
  'demo/routes.ts': '/api',
  'forecast/routes.ts': '/api',
  'backup/routes.ts': '/api',
  'esop/routes.ts': '/api',
};

async function* sources(dir) {
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) yield* sources(path);
    else if (entry.name.endsWith('.ts') && !entry.name.endsWith('.test.ts')) yield path;
  }
}

export async function verifyInventory(root = repoRoot) {
  const ts = createRequire(join(repoRoot, 'package.json'))('typescript');
  const sourceRoot = join(root, 'apps', 'api', 'src');
  const found = new Map();
  for await (const file of sources(sourceRoot)) {
    const name = relative(sourceRoot, file).replaceAll('\\', '/');
    const text = await readFile(file, 'utf8');
    const tree = ts.createSourceFile(name, text, ts.ScriptTarget.Latest, true);
    const receivers = new Set(['app', 'router']);
    const visit = (node) => {
      if (ts.isVariableDeclaration(node) && ts.isIdentifier(node.name) && node.initializer) {
        const value = node.initializer;
        if ((ts.isCallExpression(value) && ['express', 'Router'].includes(value.expression.getText(tree))) ||
            (ts.isIdentifier(value) && receivers.has(value.text))) receivers.add(node.name.text);
      }
      if (ts.isCallExpression(node) &&
          (ts.isPropertyAccessExpression(node.expression) || ts.isElementAccessExpression(node.expression)) &&
          receivers.has(node.expression.expression.getText(tree))) {
        if (!ts.isPropertyAccessExpression(node.expression)) throw new Error(`Uninventoried computed route in ${name}`);
        const method = node.expression.name.text;
        if (method === 'route') throw new Error(`Uninventoried chained route in ${name}`);
        if (['get', 'post', 'patch', 'put', 'delete', 'head', 'options', 'all'].includes(method)) {
          const argument = node.arguments[0];
          if (name === 'server.ts' && method === 'get' && argument?.getText(tree) === '/.*/') {
            ts.forEachChild(node, visit);
            return;
          }
          if (!argument || !ts.isStringLiteral(argument) || mounts[name] === undefined) {
            throw new Error(`Uninventoried route declaration in ${name}`);
          }
          const key = `${method.toUpperCase()} ${mounts[name]}${argument.text}`;
          if (found.has(key)) throw new Error(`Duplicate route: ${key}`);
          found.set(key, `${name}:${tree.getLineAndCharacterOfPosition(node.getStart(tree)).line + 1}`);
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(tree);
  }
  const expected = new Set(endpoints.map((entry) => entry.key));
  const missing = [...expected].filter((key) => !found.has(key));
  const added = [...found.keys()].filter((key) => !expected.has(key));
  if (missing.length || added.length) {
    throw new Error(`Route inventory drift; absent=${missing.join(',')}; added=${added.join(',')}`);
  }
  const server = await readFile(join(sourceRoot, 'server.ts'), 'utf8');
  for (const factory of ['buildDemoRoutes', 'buildForecastRoutes', 'buildBackupRoutes', 'buildEsopRoutes']) {
    if (!new RegExp(`app\\.use\\(\\s*'/api',[\\s\\S]*?${factory}\\(`).test(server)) {
      throw new Error(`Unverified router mount: ${factory}`);
    }
  }
  return endpoints.map((entry) => ({ ...entry, source: found.get(entry.key) }));
}

export function coverageReport(passed, failed = []) {
  const required = requiredGates();
  const unknown = [...passed].filter((gate) => !required.includes(gate));
  if (unknown.length) throw new Error(`Unknown coverage gate: ${unknown[0]}`);
  const blocked = required.filter((gate) => !passed.has(gate));
  return {
    result: failed.length ? 'FAIL' : blocked.length ? 'BLOCKED' : 'PASS',
    passed: passed.size, required: required.length, failed, blocked,
  };
}
