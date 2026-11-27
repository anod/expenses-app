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
