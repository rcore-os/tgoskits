/**
 * Compare one build against a rolling baseline.
 *
 * The baseline of a series at a build is the mean of its most recent valid
 * data points before that build, after dropping one maximum and one minimum,
 * so a single outlier does not move it. Neither the build itself nor any
 * point after it takes part, which keeps a historic build comparable with the
 * newest one and leaves a metric that shows up for the first time without a
 * baseline. Status is decided by the relative change against that baseline,
 * read in the direction of the metric.
 */

export const THRESHOLDS = {
  /** Relative change that still counts as stable. */
  stable: 0.05,
  /** Relative degradation that counts as a regression. */
  regression: 0.1,
};

/** Valid data points before the current build that form one baseline. */
export const BASELINE_WINDOW = 10;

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

function lastSeenIndex(values) {
  for (let index = values.length - 1; index >= 0; index -= 1) {
    if (isFiniteNumber(values[index])) return index;
  }
  return -1;
}

/**
 * Baseline of `values` at `endIndex`: the mean of the most recent
 * `windowSize` valid points up to and including `endIndex`, without one
 * maximum and one minimum. Nulls are skipped, so a gap does not shrink the
 * window, and nothing after `endIndex` takes part.
 *
 * Fewer points than the window are used as they are. One or two points carry
 * no outlier to drop, so they are averaged as they are; no valid point at all
 * means there is no baseline.
 */
export function baselineOf(values, endIndex, windowSize = BASELINE_WINDOW) {
  if (!Array.isArray(values) || !Number.isInteger(endIndex) || endIndex < 0) return null;
  const limit = Number.isInteger(windowSize) && windowSize > 0 ? windowSize : BASELINE_WINDOW;
  const points = [];
  for (
    let index = Math.min(endIndex, values.length - 1);
    index >= 0 && points.length < limit;
    index -= 1
  ) {
    if (isFiniteNumber(values[index])) points.push(values[index]);
  }
  if (points.length === 0) return null;
  const kept =
    points.length > 2 ? [...points].sort((left, right) => left - right).slice(1, -1) : points;
  return kept.reduce((sum, value) => sum + value, 0) / kept.length;
}

/**
 * Compare one series at `currentIndex` against its baseline.
 * `delta` is the relative change against the baseline.
 */
export function compareSeries(series, currentIndex) {
  const values = Array.isArray(series.values) ? series.values : [];
  const current =
    Number.isInteger(currentIndex) && currentIndex >= 0 && isFiniteNumber(values[currentIndex])
      ? values[currentIndex]
      : null;
  // Only observations in front of the current build form the baseline, so a
  // metric the current build measures for the first time has nothing to be
  // compared against and stays `new` instead of being read as unchanged.
  const baseline = baselineOf(values, currentIndex - 1);
  const result = {
    seriesId: series.id,
    series,
    direction: series.direction,
    current,
    baseline,
    delta: null,
    status: 'new',
    lastSeenIndex: lastSeenIndex(values),
  };
  if (current === null) return {...result, status: 'absent'};
  if (baseline === null) return result;

  const scale = Math.abs(baseline);
  const delta = scale === 0 ? null : (current - baseline) / scale;
  if (series.direction === 'neutral') return {...result, delta, status: 'neutral'};
  if (delta === null) return {...result, status: 'stable'};

  // A positive `worse` means the current value is worse than the baseline in
  // the direction of the metric; a negative one means it improved.
  const worse = series.direction === 'higher' ? -delta : delta;
  let status = 'stable';
  if (worse > THRESHOLDS.regression) status = 'regressed';
  else if (worse > THRESHOLDS.stable) status = 'watch';
  else if (-worse > THRESHOLDS.stable) status = 'improved';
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
    // A metric without earlier observations has no ratio to contribute.
    if (item.status === 'new') continue;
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
 * Inclusive build range a chart shows. The window always ends at the current
 * build, so builds after it never appear; a size of zero shows every build up
 * to the current one.
 */
export function windowBounds(currentIndex, size, buildCount) {
  if (buildCount <= 0) return {start: 0, end: -1};
  if (!Number.isInteger(currentIndex) || currentIndex < 0 || currentIndex >= buildCount) {
    return {start: 0, end: buildCount - 1};
  }
  const end = currentIndex;
  if (!Number.isInteger(size) || size <= 0) return {start: 0, end};
  return {start: Math.max(0, end - size + 1), end};
}
