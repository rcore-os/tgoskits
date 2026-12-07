/**
 * Cross-source summary of the latest build of every benchmark source.
 *
 * This is what the page shows before a source is chosen: one card per source
 * and one row per case, each compared against its own baseline with the same
 * rules the source page uses, so drilling into a case shows the same numbers.
 * Cases stay grouped by source, AxVisor before StarryOS, and inside a group
 * they keep the order the source page lists them in.
 */

import {CATEGORIES, categoryTitle} from './catalog.js';
import {compareSeries, referenceIndices, summarizeComparisons} from './compare.js';

/** Builds each case trend covers. */
export const OVERVIEW_WINDOW = 10;

function comparisonsAt(source, benchmarkCase, index) {
  const indices = referenceIndices('auto', index);
  const items = [];
  for (const seriesId of benchmarkCase.seriesIds) {
    const series = source.seriesById.get(seriesId);
    if (series) items.push(compareSeries(series, index, indices));
  }
  return items;
}

/**
 * Composite index of one case at every build of the recent window, each build
 * against its own baseline. `1` means no net change, so a falling line is a
 * case that keeps getting worse; a build without a baseline has no value.
 */
export function caseTrend(source, benchmarkCase, windowSize = OVERVIEW_WINDOW) {
  const lastIndex = source.builds.length - 1;
  const start = Math.max(0, lastIndex - windowSize + 1);
  const trend = [];
  for (let index = start; index <= lastIndex; index += 1) {
    trend.push(summarizeComparisons(comparisonsAt(source, benchmarkCase, index)).score);
  }
  return trend;
}

function caseRow(source, benchmarkCase, windowSize) {
  const lastIndex = source.builds.length - 1;
  // A metric the latest build did not measure is history, exactly as on the
  // source page, so it neither counts nor drags the composite index.
  const present = comparisonsAt(source, benchmarkCase, lastIndex).filter(
    (item) => item.current !== null,
  );
  const summary = summarizeComparisons(present);
  return {
    sourceId: source.id,
    sourceTitle: source.title,
    caseId: benchmarkCase.id,
    title: benchmarkCase.title,
    category: benchmarkCase.category,
    metrics: present.length,
    total: benchmarkCase.seriesIds.length,
    counts: summary.counts,
    score: summary.score,
    comparable: summary.comparable,
    status: summary.status,
    trend: caseTrend(source, benchmarkCase, windowSize),
  };
}

function sourceSummary(source) {
  const lastIndex = source.builds.length - 1;
  const indices = referenceIndices('auto', lastIndex);
  const summary = summarizeComparisons(
    source.series.map((series) => compareSeries(series, lastIndex, indices)),
  );
  return {
    id: source.id,
    title: source.title,
    builds: source.builds.length,
    firstDate: source.builds[0].date,
    currentBuild: source.builds[lastIndex],
    summary,
  };
}

function compareText(left, right) {
  if (left === right) return 0;
  return left < right ? -1 : 1;
}

/** AxVisor first, then StarryOS; a source that is neither goes last, by id. */
const SOURCE_ORDER = ['axvisor', 'starry'];

function compareSources(left, right) {
  const rank = (id) => {
    const index = SOURCE_ORDER.indexOf(id);
    return index === -1 ? SOURCE_ORDER.length : index;
  };
  return rank(left.id) - rank(right.id) || compareText(left.id, right.id);
}

/**
 * One card per source and one row per case, for the overview the page shows
 * before a source is chosen. Rows are grouped by source; `source.cases` is
 * already in the order the source page lists them. A case the latest build
 * did not measure is left out, exactly as the source page hides it.
 */
export function summarizeSources(sources, options = {}) {
  const windowSize = options.window ?? OVERVIEW_WINDOW;
  const ordered = [...sources].sort(compareSources);
  const cases = [];
  for (const source of ordered) {
    for (const benchmarkCase of source.cases) {
      const row = caseRow(source, benchmarkCase, windowSize);
      if (row.metrics > 0) cases.push(row);
    }
  }
  return {sources: ordered.map(sourceSummary), cases};
}

/**
 * One entry per performance category, aggregated over every source: how the
 * metrics of that category are doing at the latest build of their own source.
 * Categories come back in catalog order, and only those that have metrics.
 */
export function summarizeCategories(sources) {
  const buckets = new Map();
  for (const source of sources) {
    const lastIndex = source.builds.length - 1;
    for (const benchmarkCase of source.cases) {
      const items = comparisonsAt(source, benchmarkCase, lastIndex).filter(
        (item) => item.current !== null,
      );
      if (items.length === 0) continue;
      const bucket = buckets.get(benchmarkCase.category) ?? {
        items: [],
        cases: 0,
        sources: new Set(),
      };
      bucket.items.push(...items);
      bucket.cases += 1;
      bucket.sources.add(source.id);
      buckets.set(benchmarkCase.category, bucket);
    }
  }

  return Object.keys(CATEGORIES)
    .filter((category) => buckets.has(category))
    .map((category) => {
      const bucket = buckets.get(category);
      const summary = summarizeComparisons(bucket.items);
      return {
        category,
        title: categoryTitle(category),
        cases: bucket.cases,
        sources: [...bucket.sources],
        metrics: bucket.items.length,
        counts: summary.counts,
        score: summary.score,
        comparable: summary.comparable,
        status: summary.status,
      };
    });
}
