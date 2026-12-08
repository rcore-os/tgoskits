/**
 * Resolve the page state against the loaded history and select what to show.
 *
 * Everything here is pure so the page can memoize it and the tests can cover
 * the rules without rendering: which build is current, what its baseline is,
 * which builds a chart shows and which series survive the filters.
 */

import {BASELINE_WINDOW, THRESHOLDS, windowBounds} from './compare.js';
import {CATEGORIES, categoryTitle} from './catalog.js';
import {buildIndex} from './history.js';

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
 * and a ten-build window that ends at the current build.
 */
export function resolveView(state, sources) {
  const source = sources.find((item) => item.id === state.source) ?? sources[0] ?? null;
  if (!source) return null;

  const lastIndex = source.builds.length - 1;
  const requested = buildIndex(source, state.build);
  const currentIndex = requested >= 0 ? requested : lastIndex;

  const requestedSize = Number(state.window);
  const windowSize = WINDOW_SIZES.includes(requestedSize) ? requestedSize : 10;
  const {start, end} = windowBounds(currentIndex, windowSize, source.builds.length);

  return {
    source,
    currentIndex,
    currentBuild: source.builds[currentIndex],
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

/** How the baseline of every series is computed. */
export function baselineLabel() {
  return `截至当前构建最近 ${BASELINE_WINDOW} 个有效数据点去掉一个最大值和一个最小值后的平均`;
}

/** How a series is classified against its baseline. */
export function thresholdText() {
  const percent = (value) => `${Math.round(value * 100)}%`;
  return (
    `劣化超过 ${percent(THRESHOLDS.regression)} 标为退化，` +
    `超过 ${percent(THRESHOLDS.stable)} 标为关注，` +
    `改善超过 ${percent(THRESHOLDS.stable)} 标为改善，其余视为持平`
  );
}

export function matchesStatus(status, filter) {
  if (filter === 'all') return true;
  if (filter === 'changed') {
    return status === 'improved' || status === 'watch' || status === 'regressed';
  }
  return status === filter;
}

/** Whether a case belongs to the selected category. No category keeps all. */
export function matchesCategory(category, filter) {
  return !filter || category === filter;
}

/**
 * Categories of the cases the current build measures, in catalog order, with
 * the number of measured cases each one holds. A category without a measured
 * case is left out, so the navigation never offers a list that is empty —
 * except for the selected one, which always stays listed. Without it, picking
 * a historic build would silently drop the category the page is filtered to.
 */
export function caseCategories(caseOptions, options = {}) {
  const {selected = ''} = options;
  const counts = new Map();
  for (const option of caseOptions) {
    if (!option.present) continue;
    counts.set(option.category, (counts.get(option.category) ?? 0) + 1);
  }
  if (selected) counts.set(selected, counts.get(selected) ?? 0);
  const known = Object.keys(CATEGORIES);
  return [...counts.keys()]
    .sort((left, right) => {
      const leftIndex = known.indexOf(left);
      const rightIndex = known.indexOf(right);
      if (leftIndex !== -1 && rightIndex !== -1) return leftIndex - rightIndex;
      if (leftIndex !== -1) return -1;
      if (rightIndex !== -1) return 1;
      return left.localeCompare(right, 'en');
    })
    .map((id) => ({id, title: categoryTitle(id), count: counts.get(id)}));
}

/** The cases of one category, or every case when no category is selected. */
export function casesOfCategory(caseOptions, category) {
  return caseOptions.filter((option) => matchesCategory(option.category, category));
}

/**
 * Cases the navigation lists under one category.
 *
 * A case the current build did not measure is history: listing it would send
 * the reader to an empty page, so it only shows when the page is asked to
 * include retired metrics, or when it is the selected case — the tree then
 * still shows where the page is and clicking it again clears the selection.
 */
export function navCases(caseOptions, category, options = {}) {
  const {retired = false, selected = ''} = options;
  return casesOfCategory(caseOptions, category).filter(
    (option) => option.present || retired || option.id === selected,
  );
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
 * series can still appear unchecked in the chart legend.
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
    direction: item.direction,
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
