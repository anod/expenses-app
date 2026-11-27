export const clientId = '11111111-1111-4111-8111-111111111111';
export const tenantId = '22222222-2222-4222-8222-222222222222';
export const allowedOid = '33333333-3333-4333-8333-333333333333';
export const issuer = `https://login.microsoftonline.com/${tenantId}/v2.0`;
export const origin = 'http://localhost:4200';
export const stamp = '2026-01-02T03:04:05.000Z';
export const graphToken = 'synthetic-graph-token-not-a-credential';

export function workbookDump() {
  const values = [
    ['source', 'day', 'description', '10-Jan-26', '10-Feb-26', '10-Mar-26'],
    ['', '', '\u0441\u0447\u0435\u0442', 10000, 9987.75, 9975.5],
    ['', 12, 'Synthetic bill', -12.25, -12.25, ''],
    ['sample-card', 31, 'Synthetic income', '', 25.5, 0],
  ];
  return {
    workbook: { name: 'synthetic.xlsx', worksheet: 'Sheet1', lastModifiedDateTime: stamp },
    dumpedAt: stamp,
    usedRange: {
      address: 'Sheet1!A1:F4', rowCount: 4, columnCount: 6, values,
      formulas: values.map((row, i) => row.map((value, j) => i === 1 && j > 3 ? '=SUM(D2:D4)' : value)),
      numberFormat: values.map((row) => row.map(() => '0.00')),
    },
  };
}

export function esopRange() {
  return {
    address: 'ESOP!A1:E8', rowCount: 8, columnCount: 5,
    values: [
      ['Grant Price', 'Grant Date', '', 'Amount', '2026-12-01'],
      [10, 43831, '', 12, 3],
      ['', '', '', '', ''],
      ['$/NIS Rate', '', '', 3.5, stamp],
      ['Current price', '', '', 25, stamp],
      ['Lock down period', '', '', 730, ''],
      ['Income tax', '', '', 0.4, ''],
      ['', '', '', '', ''],
    ],
  };
}

export const statePaths = [
  '/api/account', '/api/cards', '/api/pots', '/api/ledger',
  '/api/recurring', '/api/settings', '/api/forecast',
];

// Benchmark datasets: synthetic, deterministic for a given UTC day (dates must
// be relative to today because asOf values may not be in the future).
export const benchmarkSizes = {
  small: { cards: 2, pots: 1, recurring: 8, ledger: 25, horizonMonths: 3 },
  large: { cards: 6, pots: 4, recurring: 60, ledger: 400, horizonMonths: 24 },
};

const addDays = (date, days) =>
  new Date(Date.parse(`${date}T00:00:00Z`) + days * 86400000).toISOString().slice(0, 10);

export function benchmarkPlan(size, today) {
  const counts = benchmarkSizes[size];
  if (!counts || !/^\d{4}-\d\d-\d\d$/.test(today) || addDays(today, 0) !== today) {
    throw new Error('Unknown benchmark workload or invalid date');
  }
  let seed = 0x5eed0000 + counts.ledger;
  const random = () => { // mulberry32: fixed seed, no Math.random
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const cents = (max) => (Math.floor(random() * max * 100) + 1) / 100;
  const id = (kind, i) => `bench-${kind}-${String(i + 1).padStart(3, '0')}`;
  const cards = Array.from({ length: counts.cards }, (_, i) => id('card', i));
  const pots = Array.from({ length: counts.pots }, (_, i) => id('pot', i));
  const channel = (i) => i % 5 < 2 ? 'bank' : i % 5 < 4 ? `cc:${cards[i % cards.length]}` : `savings:${pots[i % pots.length]}`;
  const horizonDays = counts.horizonMonths * 30;
  const requests = [
    ['PATCH', '/api/settings', {
      threshold: 500, timezone: 'UTC', horizonMonths: counts.horizonMonths, currency: 'ILS',
      spendingBudget: { monthlyAllowance: 1500, remaining: 640.5, asOf: today },
    }],
    ['PATCH', '/api/account', { bankBalance: 25000.37, asOf: addDays(today, -1) }],
    ...cards.map((cardId, i) => ['POST', '/api/cards', {
      id: cardId, name: `Synthetic card ${i + 1}`, currentDebit: cents(3000), asOf: addDays(today, -(i % 4)),
      billingDayOfMonth: [2, 10, 15, 28, 31][i % 5], mode: i % 3 === 2 ? 'debit' : 'credit',
    }]),
    ...pots.map((potId, i) => ['POST', '/api/pots', {
      id: potId, name: `Synthetic pot ${i + 1}`, balance: cents(20000), asOf: addDays(today, -(i % 3)),
    }]),
    ...Array.from({ length: counts.recurring }, (_, i) => {
      const cadence = i % 10 === 9 ? { kind: 'monthly_prediction' } : i % 3 === 1
        ? { kind: 'weekly', dayOfWeek: i % 7 } : { kind: 'monthly', day: (i * 7) % 31 + 1, monthEndPolicy: 'clamp' };
      const sign = i % 7 === 0 ? 1 : -1;
      const ends = i % 5 === 4;
      return ['POST', '/api/recurring', {
        id: id('recurring', i), description: `Synthetic recurring ${i + 1}`,
        amount: sign * cents(sign > 0 ? 12000 : 900), channel: channel(i), cadence,
        startDate: addDays(today, -(30 + (i * 13) % 400)),
        ...(ends ? { endDate: addDays(today, 30 + (i * 17) % 600) } : {}),
        ...(ends && cadence.kind === 'monthly' ? { fullPrice: sign * cents(6000) } : {}),
      }];
    }),
    ...Array.from({ length: counts.ledger }, (_, i) => {
      const offset = Math.floor(random() * (horizonDays + 90)) - 90;
      return ['POST', '/api/ledger', {
        id: id('ledger', i), description: `Synthetic ledger ${i + 1}`,
        amount: i % 11 === 0 ? cents(2500) : -cents(400), channel: channel(i + 1),
        date: addDays(today, offset), status: offset < 0 && i % 4 !== 0 ? 'cleared' : 'pending',
      }];
    }),
  ];
  return { counts, requests };
}

export function inputs(today) {
  return {
    account: { bankBalance: 12345.67, asOf: today },
    card: { name: 'Synthetic card', currentDebit: 12.34, asOf: today, billingDayOfMonth: 31, mode: 'credit' },
    pot: { name: 'Synthetic pot', balance: 101.25, asOf: today },
    ledger: { description: 'Synthetic ledger', amount: -0.01, channel: 'bank', date: today, status: 'pending' },
    recurring: {
      description: 'Synthetic recurring', amount: -12.34, channel: 'bank',
      startDate: today, cadence: { kind: 'monthly', day: Number(today.slice(-2)), monthEndPolicy: 'clamp' },
    },
    settings: { threshold: 100, timezone: 'UTC', horizonMonths: 1, currency: 'ILS' },
    budget: { spendingBudget: { monthlyAllowance: 90.01, remaining: 30.02, asOf: today } },
  };
}
