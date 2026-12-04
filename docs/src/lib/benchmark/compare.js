/**
 * Compare one build against a baseline.
 *
 * The baseline is either one build (`prev` or an explicit build) or the median
 * of the most recent builds before the current one (`auto`). Status is decided
 * against the reference range instead of the median alone, so a noisy series
 * keeps a wide normal range and a quiet series stays strict: a value inside
 * the range plus a tolerance is stable, a value worse than every reference
 * point by more than the tolerance is a watch, and by more than the regression
 * threshold is a regression.
 */

export const THRESHOLDS = {
  /** Relative tolerance around the reference range that still counts as stable. */
  stable: 0.05,
  /** Relative excess beyond the reference range that counts as a regression. */
  regression: 0.1,
  /** Number of builds before the current one that form the robust baseline. */
  referenceBuilds: 5,
};

export const STATUSES = [
  'regressed',
  'watch',
  'improved',
  'stable',
  'new',
  'absent',
  'neutral',
];

const isFiniteNumber = (value) => typeof value === 'number' && Number.isFinite(value);

/**
 * Build indices that form the reference for `currentIndex`.
 * `auto` uses up to `THRESHOLDS.referenceBuilds` earlier builds.
 */
export function referenceIndices(mode, currentIndex, explicitIndex = null) {
  if (!Number.isInteger(currentIndex) || currentIndex < 0) return [];
  if (mode === 'prev') return currentIndex > 0 ? [currentIndex - 1] : [];
  if (mode === 'build') {
    if (!Number.isInteger(explicitIndex) || explicitIndex < 0) return [];
    return explicitIndex === currentIndex ? [] : [explicitIndex];
  }
  const start = Math.max(0, currentIndex - THRESHOLDS.referenceBuilds);
  const indices = [];
  for (let index = start; index < currentIndex; index += 1) indices.push(index);
  return indices;
}

export function summarizeReference(values) {
  const numbers = values.filter(isFiniteNumber).sort((left, right) => left - right);
  if (numbers.length === 0) return {count: 0, median: null, min: null, max: null};
  const middle = Math.floor(numbers.length / 2);
  const median =
    numbers.length % 2 === 0
      ? (numbers[middle - 1] + numbers[middle]) / 2
      : numbers[middle];
  return {count: numbers.length, median, min: numbers[0], max: numbers[numbers.length - 1]};
}

function lastSeenIndex(values) {
  for (let index = values.length - 1; index >= 0; index -= 1) {
    if (isFiniteNumber(values[index])) return index;
  }
  return -1;
}

/**
 * Compare one series at `currentIndex` against the builds in `indices`.
 * `delta` is the relative change against the baseline median.
 */
export function compareSeries(series, currentIndex, indices) {
  const current =
    Number.isInteger(currentIndex) && currentIndex >= 0
      ? (series.values[currentIndex] ?? null)
      : null;
  const reference = summarizeReference(indices.map((index) => series.values[index]));
  const result = {
    seriesId: series.id,
    series,
    direction: series.direction,
    current,
    baseline: reference.median,
    reference,
    delta: null,
    status: 'new',
    lastSeenIndex: lastSeenIndex(series.values),
  };
  if (current === null) return {...result, status: 'absent'};
  if (reference.count === 0 || reference.median === null) return result;

  const scale = Math.abs(reference.median);
  const delta = scale === 0 ? null : (current - reference.median) / scale;
  if (scale === 0) return {...result, delta, status: 'stable'};
  if (series.direction === 'neutral') return {...result, delta, status: 'neutral'};

  const worse =
    series.direction === 'higher' ? reference.min - current : current - reference.max;
  const better =
    series.direction === 'higher' ? current - reference.max : reference.min - current;
  const worseExcess = worse / scale;
  const betterExcess = better / scale;

  let status = 'stable';
  if (worseExcess > THRESHOLDS.regression) status = 'regressed';
  else if (worseExcess > THRESHOLDS.stable) status = 'watch';
  else if (betterExcess > THRESHOLDS.stable) status = 'improved';
  return {...result, delta, status};
}

/**
 * Count statuses and compute one direction-adjusted index: the geometric mean
 * of `current / baseline` for higher-is-better series and
 * `baseline / current` for lower-is-better ones. `1` means "no net change".
 */
export function summarizeComparisons(comparisons) {
  const counts = Object.fromEntries(STATUSES.map((status) => [status, 0]));
  const ratios = [];
  for (const item of comparisons) {
    counts[item.status] += 1;
    if (item.direction === 'neutral' || item.delta === null) continue;
    if (!isFiniteNumber(item.current) || !isFiniteNumber(item.baseline)) continue;
    const ratio = item.direction === 'higher' ? item.current / item.baseline : item.baseline / item.current;
    if (isFiniteNumber(ratio) && ratio > 0) ratios.push(ratio);
  }
  const score =
    ratios.length === 0
      ? null
      : Math.exp(ratios.reduce((sum, ratio) => sum + Math.log(ratio), 0) / ratios.length);
  return {counts, score, comparable: ratios.length, status: scoreStatus(score)};
}

/** Classify the composite index with the same thresholds as one series. */
function scoreStatus(score) {
  if (score === null) return 'neutral';
  const change = score - 1;
  if (change > THRESHOLDS.stable) return 'improved';
  if (change < -THRESHOLDS.regression) return 'regressed';
  if (change < -THRESHOLDS.stable) return 'watch';
  return 'stable';
}

/**
 * Inclusive build range a chart shows. The window ends at the current build
 * (or a later baseline) and always contains the current build and its
 * reference builds, so a comparison never falls outside the chart.
 */
export function windowBounds(currentIndex, indices, size, buildCount) {
  if (buildCount <= 0) return {start: 0, end: -1};
  const positions = [currentIndex, ...indices].filter(
    (index) => Number.isInteger(index) && index >= 0 && index < buildCount,
  );
  if (positions.length === 0) return {start: 0, end: buildCount - 1};
  const lowest = Math.min(...positions);
  const highest = Math.max(...positions);
  if (!Number.isInteger(size) || size <= 0) return {start: 0, end: buildCount - 1};
  const end = highest;
  const start = Math.max(0, Math.min(lowest, end - size + 1));
  return {start, end};
}
