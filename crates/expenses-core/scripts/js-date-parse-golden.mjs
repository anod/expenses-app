#!/usr/bin/env node
// Golden data for `src/js_date.rs`, the Rust port of V8's `Date.parse`.
//
// Run from `crates/expenses-core` with the API's Node (22.x):
//   node scripts/js-date-parse-golden.mjs            check tests/fixtures/js-date-parse.json against this Node
//   node scripts/js-date-parse-golden.mjs --write    regenerate the fixture
//   node scripts/js-date-parse-golden.mjs --core <core_fixture binary> [--fuzz N] [--seed S]
//       also send the fixture and N seeded random strings through `core_fixture calls`
//       and compare every Rust result with this Node's `Date.parse`
//
// The time zone is pinned to UTC, like the deployed container, before any Date call.
// `cargo test` checks the Rust port against the committed fixture without Node.
import { spawnSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

process.env.TZ = 'UTC';
if (new Date(2026, 0, 1).getTimezoneOffset() !== 0 || new Date(2026, 6, 1).getTimezoneOffset() !== 0) {
  throw new Error('could not switch this Node to TZ=UTC');
}

const FIXTURE = fileURLToPath(new URL('../tests/fixtures/js-date-parse.json', import.meta.url));
const FIXTURE_SEED = 20260307;
const GENERATED_CASES = 600;

const parse = (s) => {
  const ms = Date.parse(s);
  return Number.isNaN(ms) ? null : ms;
};

// Strings an Excel cell or a person could plausibly type, plus V8 edge cases.
const HANDPICKED = [
  // ES5 ISO forms.
  '2026-03-07', '2026-03', '2026', '0000-01-01', '9999-12-31', '1970-01-01T00:00:00Z',
  '2026-03-07T10:00', '2026-03-07T10:00:30', '2026-03-07T10:00:30.5', '2026-03-07T10:00:30.12',
  '2026-03-07T10:00:30.123', '2026-03-07T10:00:30.123456789', '2026-03-07T10:00:30.0001Z',
  '2026-03-07T10:00:30.123Z', '2026-03-07t10:00:30z', '2026-03-07T10:00:30+02:00',
  '2026-03-07T10:00:30-05:30', '2026-03-07T10:00:30+0200', '2026-03-07T10:00+23:59',
  '2026-03-07T24:00', '2026-03-07T24:00:00.000Z', '+002026-03-07', '-000001-01-01T00:00:00Z',
  '+275760-09-13T00:00:00.000Z', '-271821-04-20T00:00:00.000Z', '-271821-04-19T00:00:00.000-01:00',
  '2026-02-30', '2026-02-31', '2026-04-31T10:00Z',
  '+275760-09-13T00:00:00.001Z', '-271821-04-19T23:59:59.999Z', '+275760-09-13T00:00:00.000-00:01',
  '-000000-01-01', '+000000-01-01', '2026-03-07T24:01', '2026-03-07T24:00:01',
  '2026-03-07T24:00:00.001', '2026-03-07T25:00', '2026-03-07T10', '2026-03-07T10:60',
  '2026-03-07T10:00:60', '2026-03-07T10:00:00.', '2026-03-07T10:00Zjunk', '2026-03-07T10:00+2',
  '2026-03-07T10:00+24:00', '2026-03-07T10:00+02', '2026-03-07T10:00+02:60', '2026-03-07T',
  '2026-03-07T10:00:00 GMT', '2026-03-07T10:00:00Z ', '2026-13-45', '2026-00-10', '2026-03-00',
  '2026-03-32', '2026-3-7', '2026-03-7', '26-03-07', '+2026-03-07', '20260307', '2026-03-07Z',
  // The same dates with a space instead of `T`, and with surrounding blanks.
  '2026-03-07 10:00', '2026-03-07 10:00:30.5', '2026-03-07 10:00Z', '2026-03-07 10:00 +02:00',
  '2026-03-07 10:00 +0200', '2026-03-07 10:00 GMT+2', ' 2026-03-07', '2026-03-07 ', '\t2026-03-07\n',
  // Month names, weekdays, comments and zones.
  'March 7, 2026', 'Mar 7 2026', 'mar 7 2026', 'MARCH 7 2026', '7 March 2026', '7 Mar 2026', '7-Mar-2026',
  'Mar-07-2026', '07-Mar-26', 'March 7', 'Mar', 'March', 'March 2026', '2026 March 7', 'Marchxyz 7 2026',
  'Maybe 7 2026', 'Sept 7 2026', 'Saturday, March 7, 2026', 'Sat, 07 Mar 2026 10:00:00 GMT',
  'Sat Mar 07 2026 10:00:00 GMT+0200 (Israel Standard Time)', 'Saturday, March 7, 2026 10:00 AM',
  'Saturday, 7 March 2026', 'Mar 7 2026 10:00 PM', 'Mar 7 2026 12:00 AM', 'Mar 7 2026 12:30 pm',
  'Mar 7 2026 10:00 am', 'Mar 7 2026 13:00 PM', 'Mar 7 2026 0:00 PM', 'Mar 7 2026 PM', 'PM Mar 7 2026',
  'Mar 7 2026 10:00:00 GMT+0200', 'Mar 7 2026 10:00:00 GMT+02:00', 'Mar 7 2026 10:00:00 GMT-02:30',
  'Mar 7 2026 10:00:00 UTC-5', 'Mar 7 2026 10:00:00 UTC+530', 'Mar 7 2026 10:00 EST', 'Mar 7 2026 10:00 edt',
  'Mar 7 2026 10:00 CST', 'Mar 7 2026 10:00 CDT', 'Mar 7 2026 10:00 MST', 'Mar 7 2026 10:00 MDT',
  'Mar 7 2026 10:00 PST', 'Mar 7 2026 10:00 PDT', 'Mar 7 2026 10:00 UT', 'Mar 7 2026 10:00 Z',
  'Mar 7 2026 Z', 'Z Mar 7 2026', 'GMT Mar 7 2026', 'Mar 7 2026 GMT', 'Mar 7 2026 GMT+2',
  'Mar 7 2026 (Israel Standard Time)', 'Mar 7 2026 (unclosed', '(Mar 7 2026)', 'Mar (7) 2026',
  'Mar 7 2026 10:00 (a (nested) comment) GMT', 'Mar 7 2026 )', ') Mar 7 2026',
  // Numeric legacy forms.
  '03/07/2026', '3/7/2026', '3/7/26', '3/7/49', '3/7/50', '3/7/99', '3/7/100', '2026/03/07', '2026/3/7 10:00',
  '12/31/1999 23:59:59', '1/31/2026', '31/12/2026', '13/1/2026', '0/0/0', '7.3.2026', '07.03.2026',
  '2026.03.07', '1 2 3', '1 2', '7', '45292', '2147483647', '1e3', '1.5', '0', '-1', '+1', '12345 abc',
  '3/7/2026 10:00:00 AM', '3/7/2026 10:00:00.123', '3/7/2026 10:00:00.1234567890', '3/7/2026 10::',
  '3/7/2026 10:', '3/7/2026 10:00:', '3/7/2026 10:00.5', '3/7/2026 10:00 15', '3/7/2026 10:00:00:00',
  '10:00 3/7/2026', '10:00 Mar 7 2026', '10:00 2026-03-07', '3/7/2026 24:00', '3/7/2026 24:01',
  '3/7/2026 10:00x', '3/7/2026 10:00Z', '3/7/2026 10:00+2', '3/7/2026 10:00 +', '3/7/2026 10:00 -1',
  '3/7/2026 10:00 +5:30', '3/7/2026 10:00 +12345', '3/7/2026 10:00 +123', '3/7/2026 10:00 + 2',
  'Mar 32 2026', 'Feb 30 2026', 'Feb 29 2025', 'Mar 0 2026', 'Mar 7 1000000', 'Mar 7 999999999',
  'Mar 7 -2026', '-2026 Mar 7', 'Mar 7 2026 -', 'Mar 7 2026 +', '- Mar 7 2026', 'Mar 7, 2026, 10:00',
  // Text around a date.
  'nonsense 2026', 'junk Mar 7 2026', 'junk1 Mar 7 2026', 'Mar 7 2026 junk', 'March 7th, 2026',
  '7th March 2026', 'Mar 7, 2026 at 10:00', 'on Mar 7 2026', 'updated: Mar 7 2026', 'T10:00', 'T 2026',
  'Sun 2026-03-07', '2026-03-07 Sun', 'not a date', 'null', 'undefined', 'NaN', 'Infinity', 'true',
  '', ' ', 'abc', '-', '+', ':', '.', '/', '()', 'Mar 7 2026 10:00 GMT+2147483647',
  // Whitespace classes, line terminators, NUL and non-ASCII words.
  '\u00a0Mar 7 2026', '\u3000Mar 7 2026', '\ufeff2026-03-07', '\u2028Mar 7 2026', 'Mar\u20287 2026',
  'Mar 7 2026\u2028', 'Mar 7 2026 10:00\u2028', 'Mar 7 2026 10:00\u2029', 'Mar 7 2026\u0085',
  'Mar\u200b7 2026', 'Mar 7 2026\u200b', '2026-03-07\u0000junk', 'Mar 7\u0000 junk', '\u0000',
  'x\u00a0Mar 7 2026', 'März 7 2026', '7 März 2026', '2026年3月7日', '7 mars 2026', 'Mär 7 2026',
  'יום שבת 7 Mar 2026', 'Mar 7 2026 😀', '😀 Mar 7 2026',
  // Offsets near the Smi limit, which V8 computes in unsigned 32-bit arithmetic.
  'Mar 7 2026 10:00 GMT+298261:00', 'Mar 7 2026 10:00 GMT+298262:00', 'Mar 7 2026 10:00 GMT+596523:00',
  'Mar 7 2026 10:00 GMT+1193046:28', 'Mar 7 2026 10:00 GMT+1193047:00', 'Mar 7 2026 10:00 GMT-596523:15',
  // Years near the time-value limit.
  'Sep 13 275760', 'Sep 14 275760', 'Apr 20 -271821', 'Sep 13 275760 00:00 GMT+0100', 'Dec 31 1000000',
];

function mulberry32(seed) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const WORDS = [
  'Jan', 'February', 'mar', 'MARCH', 'Apr', 'may', 'June', 'jul', 'Aug', 'Sept', 'Oct', 'nov', 'December',
  'Marchxyz', 'Sat', 'Saturday', 'sun', 'GMT', 'UTC', 'UT', 'Z', 'z', 'EST', 'pdt', 'CST', 'AM', 'pm',
  'T', 't', 'at', 'th', 'of', 'foo', 'x', 'März', '年', 'שבת', 'é', '😀', 'A', 'B', '[', '_', '`', '~',
];
const SYMBOLS = [':', '-', '+', '.', '/', ',', '(', ')', '::', '\u0000', '#', "'", '"', '*'];
const SPACES = [' ', ' ', ' ', '  ', '\t', '\n', '\r', '\u00a0', '\u2028', '\u3000', '\ufeff', '\u0085', '\u200b'];

function generator(seed) {
  const random = mulberry32(seed);
  const int = (n) => Math.floor(random() * n);
  const pick = (xs) => xs[int(xs.length)];
  const chance = (p) => random() < p;
  const digits = (n) => Array.from({ length: n }, () => int(10)).join('');
  const pad = (n, width) => String(n).padStart(width, '0');
  const number = () => digits(pick([1, 1, 2, 2, 2, 3, 4, 4, 6, 9, 10, 12]));
  const sep = () => (chance(0.75) ? ' ' : chance(0.5) ? '' : pick(SPACES));

  const tokens = () => {
    const out = [];
    for (let i = 0, n = 1 + int(8); i < n; i++) {
      out.push(pick([number, number, number, () => pick(WORDS), () => pick(WORDS), () => pick(SYMBOLS)])());
      out.push(sep());
    }
    return out.join('').trimEnd();
  };

  const year = () =>
    pick([
      () => pad(int(10000), 4),
      () => pad(1900 + int(200), 4),
      () => `${pick(['+', '-'])}${pad(int(1_000_000), 6)}`,
      () => pick(['+275760', '-271821', '+275759', '-271820', '-000000', '+000000']),
    ])();
  const two = (hi) => pad(int(hi), 2);
  const iso = () => {
    let s = year();
    if (chance(0.85)) s += `-${two(14)}`;
    if (chance(0.8)) s += `-${two(33)}`;
    if (chance(0.6)) {
      s += `${pick(['T', 'T', 't', ' ', ''])}${two(26)}`;
      if (chance(0.95)) s += `:${two(61)}`;
      if (chance(0.6)) s += `:${two(61)}`;
      if (chance(0.4)) s += `.${digits(1 + int(10))}`;
      if (chance(0.5)) s += pick(['Z', 'z', `+${two(25)}:${two(61)}`, `-${two(25)}${two(61)}`, `+${two(25)}`, ' GMT', 'Zx']);
    }
    if (chance(0.1)) s += pick(SPACES) + tokens();
    return s;
  };

  const MONTHS = ['January', 'Feb', 'mar', 'APRIL', 'May', 'jun', 'July', 'Aug', 'Sep', 'October', 'Nov', 'dec'];
  const time = () => {
    let s = `${int(26)}:${two(61)}`;
    if (chance(0.5)) s += `:${two(61)}`;
    if (chance(0.2)) s += `.${digits(1 + int(5))}`;
    if (chance(0.3)) s += ` ${pick(['AM', 'PM', 'am', 'pm'])}`;
    if (chance(0.4)) {
      s += ` ${pick(['GMT', 'UTC', 'UT', 'Z', 'EST', 'PDT', ''])}${pick(['+', '-'])}`;
      s += pick([two(25), `${two(25)}${two(61)}`, `${two(25)}:${two(61)}`, digits(1 + int(7)), `${int(1_300_000)}:${two(61)}`]);
    }
    if (chance(0.15)) s += ` (${pick(['Israel Standard Time', 'GMT', 'x(y)z', ''])})`;
    return s;
  };
  const legacy = () => {
    const y = pick([() => String(1950 + int(100)), () => pad(int(100), 2), () => String(int(1_000_000)), () => '275760']);
    const d = String(int(34));
    const m = pick(MONTHS);
    const parts = pick([
      () => [m, `${d}${pick(['', ','])}`, y()],
      () => [d, m, y()],
      () => [`${d}-${m}-${y()}`],
      () => [`${int(14)}/${d}/${y()}`],
      () => [`${y()}/${int(14)}/${d}`],
      () => [`${d}.${int(14)}.${y()}`],
      () => [m, d],
      () => [y(), m, d],
    ])();
    if (chance(0.3)) parts.unshift(`${pick(['Sat', 'Saturday', 'sun', 'Mon'])}${pick(['', ','])}`);
    if (chance(0.5)) parts.push(time());
    if (chance(0.1)) parts.splice(int(parts.length + 1), 0, pick(WORDS));
    if (chance(0.1)) parts.splice(int(parts.length + 1), 0, pick(SYMBOLS));
    return parts.join(chance(0.9) ? ' ' : pick(SPACES));
  };

  return () => pick([tokens, iso, iso, legacy, legacy])();
}

function generate(count, seed, exclude = new Set()) {
  const next = generator(seed);
  const seen = new Set(exclude);
  const out = [];
  for (let attempts = 0; out.length < count && attempts < count * 20; attempts++) {
    const s = next();
    if (!seen.has(s)) {
      seen.add(s);
      out.push(s);
    }
  }
  return out;
}

const asciiJson = (value) =>
  JSON.stringify(value).replace(/[\u007f-\uffff]/g, (c) => `\\u${c.charCodeAt(0).toString(16).padStart(4, '0')}`);

function compareWithCore(core, inputs) {
  let mismatches = 0;
  for (let i = 0; i < inputs.length; i += 5000) {
    const batch = inputs.slice(i, i + 5000);
    const calls = batch.map((s) => ({ fn: 'jsDateParse', args: [s] }));
    const run = spawnSync(core, ['calls'], { input: JSON.stringify(calls), maxBuffer: 1 << 28 });
    if (run.status !== 0) throw new Error(`core_fixture failed: ${run.stderr}`);
    const results = JSON.parse(run.stdout.toString());
    batch.forEach((s, j) => {
      const expected = parse(s);
      const actual = 'ok' in results[j] ? results[j].ok : `error: ${results[j].err}`;
      if (actual !== expected) {
        if (++mismatches <= 20) console.log(`mismatch ${asciiJson(s)}: node=${expected} rust=${asciiJson(actual)}`);
      }
    });
  }
  return mismatches;
}

const args = process.argv.slice(2);
const option = (name) => {
  const i = args.indexOf(name);
  return i < 0 ? undefined : args[i + 1];
};
const runtime = { node: process.version, v8: process.versions.v8, tz: 'UTC' };

if (args.includes('--write')) {
  const handpicked = [...new Set(HANDPICKED)];
  const inputs = [...handpicked, ...generate(GENERATED_CASES, FIXTURE_SEED, new Set(handpicked))];
  const bad = inputs.find((s) => !s.isWellFormed());
  if (bad !== undefined) throw new Error(`lone surrogate in ${asciiJson(bad)}`);
  const cases = inputs.map((s) => `    ${asciiJson([s, parse(s)])}`);
  const header = { ...runtime, generator: 'scripts/js-date-parse-golden.mjs', seed: FIXTURE_SEED };
  const head = asciiJson(header).slice(0, -1);
  writeFileSync(FIXTURE, `${head},\n  "cases": [\n${cases.join(',\n')}\n  ]\n}\n`);
  const accepted = inputs.filter((s) => parse(s) !== null).length;
  console.log(`wrote ${inputs.length} cases (${accepted} accepted, ${inputs.length - accepted} rejected) to ${FIXTURE}`);
} else {
  const fixture = JSON.parse(readFileSync(FIXTURE, 'utf8'));
  if (fixture.node !== runtime.node || fixture.v8 !== runtime.v8) {
    console.log(`note: fixture from Node ${fixture.node} (V8 ${fixture.v8}); running Node ${runtime.node} (V8 ${runtime.v8})`);
  }
  let failures = 0;
  for (const [s, ms] of fixture.cases) {
    if (parse(s) !== ms) {
      if (++failures <= 20) console.log(`fixture drift ${asciiJson(s)}: fixture=${ms} node=${parse(s)}`);
    }
  }
  console.log(`${fixture.cases.length} fixture cases, ${failures} differ from this Node`);
  const core = option('--core');
  if (core) {
    const fuzz = Number(option('--fuzz') ?? 20000);
    const seed = Number(option('--seed') ?? 1);
    const inputs = [...fixture.cases.map(([s]) => s), ...generate(fuzz, seed)];
    const mismatches = compareWithCore(core, inputs);
    const accepted = inputs.filter((s) => parse(s) !== null).length;
    console.log(
      `${inputs.length} strings (fixture + ${fuzz} fuzz, seed ${seed}; ${accepted} accepted, ` +
        `${inputs.length - accepted} rejected) through Rust: ${mismatches} mismatches`,
    );
    failures += mismatches;
  }
  process.exitCode = failures ? 1 : 0;
}
