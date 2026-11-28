import { describe, expect, it } from 'vitest';
import { calculateEsop } from './calculate.js';
import type { EsopAssumptions, EsopGrant } from './types.js';

/** Market assumptions from the workbook's ESOP sheet, as the API parses them. */
const WORKBOOK_ASSUMPTIONS: Omit<EsopAssumptions, 'asOf'> = {
  usdNisRate: 2.99,
  currentPriceUsd: 420.26,
  lockDownDays: 730,
  incomeTaxRate: 0.55,
  usdNisRateUpdatedAt: null,
  currentPriceUsdUpdatedAt: null,
};

function workbookGrant(
  row: number,
  grantPriceUsd: number,
  grantDate: string,
  amount: number,
  unlocks: [string, number][],
): EsopGrant {
  return {
    id: `excel:${row}`,
    grantPriceUsd,
    grantDate,
    amount,
    unlocks: unlocks.map(([date, n]) => ({ date, amount: n })),
  };
}

/** Grants parsed from a dumped workbook with May and Aug 2026 unlock columns. */
const dumped = {
  assumptions: WORKBOOK_ASSUMPTIONS,
  grants: [
    workbookGrant(2, 211.02, '2020-08-31', 11, [['2026-05-31', 5], ['2026-08-31', 5]]),
    workbookGrant(3, 239.06, '2021-08-15', 20, [['2026-05-31', 5], ['2026-08-31', 5]]),
    workbookGrant(4, 277.19, '2022-08-31', 29, [['2026-05-31', 8], ['2026-08-31', 7]]),
    workbookGrant(5, 328.83, '2023-08-31', 38, [['2026-05-31', 10], ['2026-08-31', 9]]),
    workbookGrant(6, 416.8, '2024-08-31', 30, [['2026-05-31', 7], ['2026-08-31', 8]]),
    workbookGrant(7, 515.35, '2025-08-31', 22, [['2026-05-31', 12], ['2026-08-31', 11]]),
  ],
};

describe('calculateEsop', () => {
  it('reproduces the workbook row calculations before any unlock date', () => {
    const result = calculateEsop(dumped.grants, {
      ...dumped.assumptions,
      asOf: '2026-05-01',
    });

    expect(result.computed[0]?.ageDays).toBeGreaterThan(730);
    expect(result.computed[0]?.stockTaxRate).toBe(0.25);
    expect(result.computed[0]?.heldAmount).toBe(11);
    expect(result.computed[4]?.ageDays).toBeLessThan(730);
    expect(result.computed[4]?.stockTaxRate).toBe(0.55);
    expect(result.computed[0]?.grossNis).toBeCloseTo(13822.3514, 6);
    expect(result.computed[0]?.incomeTaxNis).toBeCloseTo(3817.24629, 6);
    expect(result.computed[0]?.stockTaxNis).toBeCloseTo(1720.4759, 6);
    expect(result.computed[0]?.netNis).toBeCloseTo(8284.62921, 6);
    expect(result.computed[0]?.effectiveTaxRate).toBeCloseTo(0.400635320991767, 12);
    expect(result.pastUnlocks).toEqual([]);
    expect(result.unblockForecasts).toHaveLength(2);
    expect(result.unblockForecasts[0]).toMatchObject({
      date: '2026-05-31',
      label: 'After May 31, 2026',
      unlockedAmount: 47,
      totalAmount: 197,
    });
    expect(result.unblockForecasts[1]).toMatchObject({
      date: '2026-08-31',
      label: 'After Aug 31, 2026',
      unlockedAmount: 92,
      totalAmount: 242,
    });
    expect(result.unblockForecasts[0]?.sumDeltaNis).toBeCloseTo(59059.1378, 6);
    expect(result.unblockForecasts[1]?.sumDeltaNis).toBeCloseTo(115605.1208, 6);
  });

  it('folds a passed unlock date into current holdings and forecasts only the future one', () => {
    // 2026-06-20 is after the May 31 unlock but before the Aug 31 unlock.
    const result = calculateEsop(dumped.grants, {
      ...dumped.assumptions,
      asOf: '2026-06-20',
    });

    // May 31 shares are now held: grant 0 is 11 + 5 = 16.
    expect(result.computed[0]?.heldAmount).toBe(16);
    expect(result.computed[0]?.grossNis).toBeCloseTo(16 * 2.99 * 420.26, 6);

    expect(result.pastUnlocks).toEqual([
      { date: '2026-05-31', label: 'May 31, 2026', amount: 47 },
    ]);

    expect(result.unblockForecasts).toHaveLength(1);
    expect(result.unblockForecasts[0]).toMatchObject({
      date: '2026-08-31',
      label: 'After Aug 31, 2026',
      unlockedAmount: 45,
      totalAmount: 242,
    });
    // Delta is measured against current holdings (which already include May 31).
    expect(result.unblockForecasts[0]?.sumDeltaNis).toBeCloseTo(45 * 2.99 * 420.26, 6);
    expect(result.unblockForecasts[0]?.netDeltaNis).toBeGreaterThan(0);
  });

  it('folds every passed unlock date and emits no forecast when all have vested', () => {
    const result = calculateEsop(dumped.grants, {
      ...dumped.assumptions,
      asOf: '2026-09-15',
    });

    expect(result.computed[0]?.heldAmount).toBe(21); // 11 + 5 + 5
    expect(result.pastUnlocks).toEqual([
      { date: '2026-05-31', label: 'May 31, 2026', amount: 47 },
      { date: '2026-08-31', label: 'Aug 31, 2026', amount: 45 },
    ]);
    expect(result.unblockForecasts).toEqual([]);
  });

  it('forecasts unlock dates across multiple years from the column dates', () => {
    const grants: EsopGrant[] = [
      {
        id: 'g1',
        grantDate: '2020-01-01',
        grantPriceUsd: 100,
        amount: 0,
        unlocks: [
          { date: '2026-05-31', amount: 10 },
          { date: '2026-08-31', amount: 10 },
          { date: '2027-05-31', amount: 10 },
          { date: '2027-08-31', amount: 10 },
        ],
      },
    ];
    const result = calculateEsop(grants, {
      usdNisRate: 4,
      currentPriceUsd: 200,
      lockDownDays: 730,
      incomeTaxRate: 0.5,
      asOf: '2026-01-01',
    });

    expect(result.pastUnlocks).toEqual([]);
    expect(result.unblockForecasts.map((f) => f.date)).toEqual([
      '2026-05-31',
      '2026-08-31',
      '2027-05-31',
      '2027-08-31',
    ]);
    expect(result.unblockForecasts.map((f) => f.label)).toEqual([
      'After May 31, 2026',
      'After Aug 31, 2026',
      'After May 31, 2027',
      'After Aug 31, 2027',
    ]);
    // Cumulative unlocked amounts across both years.
    expect(result.unblockForecasts.map((f) => f.unlockedAmount)).toEqual([10, 20, 30, 40]);
    expect(result.unblockForecasts.map((f) => f.totalAmount)).toEqual([10, 20, 30, 40]);
  });

  it('returns null effective tax rates when gross proceeds are zero', () => {
    const result = calculateEsop(
      [{ id: 'g1', grantDate: '2024-01-01', grantPriceUsd: 10, amount: 0 }],
      {
        usdNisRate: 3.5,
        currentPriceUsd: 100,
        lockDownDays: 730,
        incomeTaxRate: 0.5,
        asOf: '2026-01-01',
      },
    );
    expect(result.computed[0]?.effectiveTaxRate).toBeNull();
    expect(result.totals.effectiveTaxRate).toBeNull();
    expect(result.pastUnlocks).toEqual([]);
    expect(result.unblockForecasts).toEqual([]);
  });
});

/**
 * First-principles NIS net for a grant at a given held amount, deliberately
 * re-derived here (not by calling calculate.ts) so these tests catch a real
 * divergence in the engine's per-grant math rather than tautologically
 * agreeing with it. Mirrors the workbook formula: gross − income tax − stock
 * tax, with the stock-tax rate switching to capital gains once the grant is
 * older than the lock-down period on the valuation date.
 */
function grantNet(
  grant: EsopGrant,
  held: number,
  assumptions: { usdNisRate: number; currentPriceUsd: number; lockDownDays: number; incomeTaxRate: number },
  valuationIso: string,
): number {
  const CAPITAL_GAINS = 0.25;
  const MS_PER_DAY = 86_400_000;
  const ageDays = Math.floor(
    (Date.parse(`${valuationIso}T00:00:00.000Z`) - Date.parse(`${grant.grantDate}T00:00:00.000Z`)) / MS_PER_DAY,
  );
  const gross = held * assumptions.usdNisRate * assumptions.currentPriceUsd;
  const incomeTax = held * grant.grantPriceUsd * assumptions.usdNisRate * assumptions.incomeTaxRate;
  const stockRate = ageDays >= assumptions.lockDownDays ? CAPITAL_GAINS : assumptions.incomeTaxRate;
  const stockTax = Math.max(0, held * (assumptions.currentPriceUsd - grant.grantPriceUsd) * assumptions.usdNisRate * stockRate);
  return gross - incomeTax - stockTax;
}

/** Shares held on `asOf`: the base amount plus every unlock already vested. */
function heldOn(grant: EsopGrant, asOf: string): number {
  return grant.amount + (grant.unlocks ?? []).filter((u) => u.date <= asOf).reduce((s, u) => s + u.amount, 0);
}

/** Shares that unlock strictly after `asOf` and on or before `through`. */
function unlockedBetween(grant: EsopGrant, asOf: string, through: string): number {
  return (grant.unlocks ?? [])
    .filter((u) => u.date > asOf && u.date <= through)
    .reduce((s, u) => s + u.amount, 0);
}

describe('grants total and forecast pill consistency', () => {
  // Mixed grant prices and ages on purpose: a grant that is already past the
  // lock-down window (2019) and one that only crosses it partway through the
  // forecast horizon (2024). This guarantees the pill cannot be reproduced by a
  // naive "total shares × one net-per-share" scaling — it must be a true
  // per-grant sum — so the test has teeth.
  const GRANTS: EsopGrant[] = [
    {
      id: 'old',
      grantDate: '2019-01-01',
      grantPriceUsd: 100,
      amount: 10,
      unlocks: [
        { date: '2026-08-31', amount: 3 },
        { date: '2026-11-30', amount: 3 },
        { date: '2027-02-28', amount: 3 },
      ],
    },
    {
      id: 'mid',
      grantDate: '2024-11-15',
      grantPriceUsd: 300,
      amount: 8,
      unlocks: [
        { date: '2026-08-31', amount: 2 },
        { date: '2026-11-30', amount: 2 },
        { date: '2027-02-28', amount: 2 },
      ],
    },
  ];
  const ASSUMPTIONS = {
    usdNisRate: 3.7,
    currentPriceUsd: 430,
    lockDownDays: 730,
    incomeTaxRate: 0.55,
    asOf: '2026-08-03',
  };

  it('current totals equal the sum of the per-grant rows', () => {
    const result = calculateEsop(GRANTS, ASSUMPTIONS);
    const sum = (pick: (r: (typeof result.computed)[number]) => number) =>
      result.computed.reduce((acc, row) => acc + pick(row), 0);

    expect(result.totals.grossNis).toBeCloseTo(sum((r) => r.grossNis), 6);
    expect(result.totals.incomeTaxNis).toBeCloseTo(sum((r) => r.incomeTaxNis), 6);
    expect(result.totals.stockTaxNis).toBeCloseTo(sum((r) => r.stockTaxNis), 6);
    expect(result.totals.netNis).toBeCloseTo(sum((r) => r.netNis), 6);
  });

  it('each forecast pill equals the grants revalued and summed at that unlock date', () => {
    const result = calculateEsop(GRANTS, ASSUMPTIONS);
    expect(result.unblockForecasts.length).toBe(3);

    for (const forecast of result.unblockForecasts) {
      let shares = 0;
      let gross = 0;
      let net = 0;
      for (const grant of GRANTS) {
        const held = heldOn(grant, ASSUMPTIONS.asOf) + unlockedBetween(grant, ASSUMPTIONS.asOf, forecast.date);
        shares += held;
        gross += held * ASSUMPTIONS.usdNisRate * ASSUMPTIONS.currentPriceUsd;
        net += grantNet(grant, held, ASSUMPTIONS, forecast.date);
      }
      expect(forecast.totalAmount).toBe(shares);
      expect(forecast.sumNis).toBeCloseTo(gross, 6);
      expect(forecast.netNis).toBeCloseTo(net, 6);
    }
  });

  it('forecast net is a true per-grant sum, not a flat per-share scaling', () => {
    const result = calculateEsop(GRANTS, ASSUMPTIONS);
    const currentShares = result.computed.reduce((s, r) => s + r.heldAmount, 0);
    const netPerShareNow = result.totals.netNis / currentShares;

    // A naive forecast (total shares × current net-per-share) diverges from the
    // real per-grant revaluation; assert the engine does NOT take that shortcut.
    const last = result.unblockForecasts.at(-1)!;
    const naive = last.totalAmount * netPerShareNow;
    expect(Math.abs(last.netNis - naive)).toBeGreaterThan(1);
  });
});

describe('reshaped workbook: unlock folded into Amount, extra forecast columns', () => {
  // Mirrors the user's edit: the earliest (already-vested) tranche is merged
  // into the Amount column and no longer has its own column, while two more
  // dated forecast columns (Nov, Feb) are added alongside the existing Aug one.
  const reshaped = {
    assumptions: WORKBOOK_ASSUMPTIONS,
    grants: [
      workbookGrant(2, 211.02, '2020-08-31', 16, [['2026-08-31', 5], ['2026-11-30', 5], ['2027-02-28', 5]]),
      workbookGrant(3, 239.06, '2021-08-15', 25, [['2026-08-31', 5], ['2026-11-30', 5], ['2027-02-28', 5]]),
      workbookGrant(4, 277.19, '2022-08-31', 34, [['2026-08-31', 8], ['2026-11-30', 7], ['2027-02-28', 7]]),
    ],
  };

  it('forecasts Aug/Nov/Feb with consistent, per-grant-summed net before any unlock', () => {
    const assumptions = { ...reshaped.assumptions, asOf: '2026-08-03' };
    const result = calculateEsop(reshaped.grants, assumptions);

    // Nothing has vested yet at asOf, so Amount is held as-is and there are no
    // folded past unlocks (the May tranche now lives inside Amount).
    expect(result.pastUnlocks).toEqual([]);
    expect(result.computed[0]?.heldAmount).toBe(16);

    expect(result.unblockForecasts.map((f) => f.label)).toEqual([
      'After Aug 31, 2026',
      'After Nov 30, 2026',
      'After Feb 28, 2027',
    ]);
    // Cumulative shares unlocked across the three dates: 18, then 35, then 52.
    expect(result.unblockForecasts.map((f) => f.unlockedAmount)).toEqual([18, 35, 52]);

    for (const forecast of result.unblockForecasts) {
      const net = reshaped.grants.reduce(
        (sum, grant) => sum + grantNet(grant, heldOn(grant, assumptions.asOf) + unlockedBetween(grant, assumptions.asOf, forecast.date), assumptions, forecast.date),
        0,
      );
      expect(forecast.netNis).toBeCloseTo(net, 6);
    }
  });
});

describe('past-lockdown totals (summary red value)', () => {
  // One grant already past the 730-day lock-down edge (2019) and one still
  // inside it (2024). The red summary value sums only the former; the all-grants
  // total includes both.
  const GRANTS: EsopGrant[] = [
    { id: 'past', grantDate: '2019-01-01', grantPriceUsd: 100, amount: 10 },
    { id: 'locked', grantDate: '2024-11-15', grantPriceUsd: 300, amount: 8 },
  ];
  const ASSUMPTIONS = {
    usdNisRate: 3.7,
    currentPriceUsd: 430,
    lockDownDays: 730,
    incomeTaxRate: 0.55,
    asOf: '2026-08-03',
  };

  it('sums only the grants that have passed the lock-down edge', () => {
    const result = calculateEsop(GRANTS, ASSUMPTIONS);
    const past = result.computed.find((r) => r.id === 'past')!;
    const locked = result.computed.find((r) => r.id === 'locked')!;
    expect(past.ageDays).toBeGreaterThanOrEqual(ASSUMPTIONS.lockDownDays);
    expect(locked.ageDays).toBeLessThan(ASSUMPTIONS.lockDownDays);

    // Independently re-derived: only the past-edge grant, valued from first
    // principles, so this catches a divergence rather than echoing the engine.
    const expectedNet = grantNet(GRANTS[0], 10, ASSUMPTIONS, ASSUMPTIONS.asOf);
    const expectedGross = 10 * ASSUMPTIONS.usdNisRate * ASSUMPTIONS.currentPriceUsd;
    expect(result.pastLockdownTotals.grossNis).toBeCloseTo(expectedGross, 6);
    expect(result.pastLockdownTotals.netNis).toBeCloseTo(expectedNet, 6);

    // Excludes the still-locked grant, so it is strictly below the all-grants total.
    expect(result.pastLockdownTotals.netNis).toBeLessThan(result.totals.netNis);
    expect(result.pastLockdownTotals.netNis).toBeGreaterThan(0);
  });

  it('equals the all-grants totals once every grant has passed the edge', () => {
    const result = calculateEsop(GRANTS, { ...ASSUMPTIONS, asOf: '2027-01-01' });
    expect(result.computed.every((r) => r.ageDays >= ASSUMPTIONS.lockDownDays)).toBe(true);
    expect(result.pastLockdownTotals.grossNis).toBeCloseTo(result.totals.grossNis, 6);
    expect(result.pastLockdownTotals.incomeTaxNis).toBeCloseTo(result.totals.incomeTaxNis, 6);
    expect(result.pastLockdownTotals.stockTaxNis).toBeCloseTo(result.totals.stockTaxNis, 6);
    expect(result.pastLockdownTotals.netNis).toBeCloseTo(result.totals.netNis, 6);
  });

  it('is empty (zero, null rate) when no grant has passed the edge', () => {
    const young: EsopGrant[] = [
      { id: 'a', grantDate: '2025-06-01', grantPriceUsd: 100, amount: 5 },
      { id: 'b', grantDate: '2025-09-01', grantPriceUsd: 120, amount: 5 },
    ];
    const result = calculateEsop(young, { ...ASSUMPTIONS, asOf: '2026-08-03' });
    expect(result.computed.every((r) => r.ageDays < ASSUMPTIONS.lockDownDays)).toBe(true);
    expect(result.pastLockdownTotals.grossNis).toBe(0);
    expect(result.pastLockdownTotals.netNis).toBe(0);
    expect(result.pastLockdownTotals.effectiveTaxRate).toBeNull();
  });
});
