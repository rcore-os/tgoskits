/**
 * Resolve the page state against the loaded history and select what to show.
 *
 * Everything here is pure so the page can memoize it and the tests can cover
 * the rules without rendering: which build is current, what its baseline is,
 * which builds a chart shows and which series survive the filters.
 */

import {THRESHOLDS, referenceIndices, windowBounds} from './compare.js';
import {buildIndex, buildLabel} from './history.js';

export const WINDOW_SIZES = [10, 30, 0];
export const STATUS_FILTERS = [
  'all',
  'changed',
  'regressed',
  'watch',
  'improved',
  'stable',
  'new',
  'absent',
];
export const VIEWS = ['charts', 'table'];

/** Charts with more series than this show an aggregated band instead of lines. */
export const MAX_CHART_LINES = 8;

const isFiniteNumber = (value) => typeof value === 'number' && Number.isFinite(value);

/**
 * Resolve the query-string state against the available sources. Unknown or
 * stale values fall back to the defaults: the first source, its newest build,
 * the robust baseline and a ten-build window.
 */
export function resolveView(state, sources) {
  const source = sources.find((item) => item.id === state.source) ?? sources[0] ?? null;
  if (!source) return null;

  const lastIndex = source.builds.length - 1;
  const requested = buildIndex(source, state.build);
  const currentIndex = requested >= 0 ? requested : lastIndex;

  let baseMode = state.base === 'prev' || state.base === 'auto' ? state.base : 'build';
  let baseIndex = baseMode === 'build' ? buildIndex(source, state.base) : null;
  if (baseMode === 'build' && (baseIndex < 0 || baseIndex === currentIndex)) {
    baseMode = 'auto';
    baseIndex = null;
  }
  const indices = referenceIndices(baseMode, currentIndex, baseIndex);

  const requestedSize = Number(state.window);
  const windowSize = WINDOW_SIZES.includes(requestedSize) ? requestedSize : 10;
  const {start, end} = windowBounds(currentIndex, indices, windowSize, source.builds.length);

  return {
    source,
    currentIndex,
    currentBuild: source.builds[currentIndex],
    baseMode,
    baseIndex,
    referenceIndices: indices,
    windowSize,
    windowStart: start,
    windowEnd: end,
    windowBuilds: source.builds.slice(start, end + 1),
    view: VIEWS.includes(state.view) ? state.view : 'charts',
    status: STATUS_FILTERS.includes(state.status) ? state.status : 'all',
    query: state.query ?? '',
    retired: Boolean(state.retired),
  };
}

export function baselineLabel(view) {
  if (view.referenceIndices.length === 0) return '没有可用的基线构建';
  if (view.baseMode === 'auto') {
    return `最近 ${view.referenceIndices.length} 次构建的中位数`;
  }
  if (view.baseMode === 'prev') return '上一次构建';
  return buildLabel(view.source.builds[view.baseIndex]);
}

export function matchesStatus(status, filter) {
  if (filter === 'all') return true;
  if (filter === 'changed') {
    return status === 'improved' || status === 'watch' || status === 'regressed';
  }
  return status === filter;
}

function matchesQuery(haystack, needle) {
  return haystack.toLowerCase().includes(needle);
}

/**
 * Series of one case that survive the filters, grouped by chart group.
 * Each entry pairs the series with its comparison, so callers never look the
 * comparison up again. A group without visible series is dropped.
 *
 * Which series a case actually draws is decided by the caller, so a hidden
 * series can still appear unchecked in the chip list.
 */
export function selectSeries(benchmarkCase, comparisons, options = {}) {
  const {retired = false, status = 'all', query = ''} = options;
  const needle = query.trim().toLowerCase();
  const groups = [];
  for (const group of benchmarkCase.groups) {
    const items = [];
    for (const seriesId of group.seriesIds) {
      const comparison = comparisons.get(seriesId);
      if (!comparison) continue;
      // A metric the current build did not measure is history: it only shows
      // when the page is asked to include retired metrics.
      if (!retired && comparison.current === null) continue;
      if (!matchesStatus(comparison.status, status)) continue;
      if (needle) {
        const series = comparison.series;
        const haystack = [
          series.id,
          series.title,
          group.title,
          group.path,
          benchmarkCase.id,
          benchmarkCase.title,
        ].join(' ');
        if (!matchesQuery(haystack, needle)) continue;
      }
      items.push(comparison);
    }
    if (items.length > 0) groups.push({group, items});
  }
  return groups;
}

/**
 * Chart lines for one group of series.
 *
 * Every series keeps the colour slot of its position in the group and carries
 * its hidden flag, so hiding a series never recolours the others and the
 * legend can still list it. The chart draws the lines that are not hidden.
 */
export function chartLines(items, hidden, colors) {
  return items.map((item, index) => ({
    id: item.seriesId,
    title: item.series.title,
    color: colors[index % colors.length],
    values: item.series.values,
    baseline: item.baseline,
    hidden: hidden.has(item.seriesId),
  }));
}

/**
 * Mean, minimum and maximum across series at every build, for charts that
 * show an aggregated band instead of one line per series.
 */
export function aggregateSeries(seriesList) {
  const length = seriesList[0]?.values.length ?? 0;
  const mean = [];
  const min = [];
  const max = [];
  for (let index = 0; index < length; index += 1) {
    const numbers = seriesList
      .map((series) => series.values[index])
      .filter(isFiniteNumber);
    if (numbers.length === 0) {
      mean.push(null);
      min.push(null);
      max.push(null);
      continue;
    }
    mean.push(numbers.reduce((sum, value) => sum + value, 0) / numbers.length);
    min.push(Math.min(...numbers));
    max.push(Math.max(...numbers));
  }
  return {mean, min, max};
}

export function referenceThresholdText() {
  return `基线区间外 ${Math.round(THRESHOLDS.stable * 100)}% 以内视为持平，劣化超过 ${Math.round(THRESHOLDS.regression * 100)}% 标为退化`;
}
