/**
 * Alerts: every metric whose relative change against its baseline is larger
 * than the stable threshold, across every source and every build in range.
 *
 * The rules are the ones the source page already uses, so an alert and the
 * chart it links to always agree: the baseline of a series at a build is the
 * mean of its most recent valid points up to and including that build, minus
 * one maximum and one minimum, and the thresholds are strict. A metric is
 * listed when it degraded by more than 10% (regressed), degraded by more than
 * 5% (watch) or improved by more than 5% (improved); everything else, and
 * every metric without a baseline, is not an alert.
 *
 * Everything here is pure, so the page can memoize one pass over the history
 * and the tests can cover the rules without rendering.
 */

import {categoryTitle} from './catalog.js';
import {compareSeries} from './compare.js';

/** Alert severities, worst first; this is also the sort order of a list. */
export const ALERT_STATUSES = ['regressed', 'watch', 'improved'];

/** Time ranges the page offers; a single date overrides all of them. */
export const ALERT_RANGES = ['latest', '7d', '30d', 'all'];

/** Builds the detail panel of one alert looks back at. */
export const ALERT_HISTORY_WINDOW = 10;

const DAY = 86400000;

const isFiniteNumber = (value) => typeof value === 'number' && Number.isFinite(value);

function compareText(left, right) {
  if (left === right) return 0;
  return left < right ? -1 : 1;
}

/** `YYYY-MM-DD` shifted by whole days; an unparsable date is returned as is. */
function shiftDate(date, days) {
  const time = Date.parse(`${date}T00:00:00Z`);
  if (!Number.isFinite(time)) return date;
  return new Date(time + days * DAY).toISOString().slice(0, 10);
}

/** The newest build date across every source; `''` when there is none. */
export function latestAlertDate(sources) {
  let latest = '';
  for (const source of sources) {
    for (const build of source.builds) {
      if (typeof build.date === 'string' && build.date > latest) latest = build.date;
    }
  }
  return latest;
}

/** Every build date that exists, newest first. */
export function alertDates(sources) {
  const dates = new Set();
  for (const source of sources) {
    for (const build of source.builds) {
      if (typeof build.date === 'string' && build.date !== '') dates.add(build.date);
    }
  }
  return [...dates].sort((left, right) => compareText(right, left));
}

/** Whether one build date belongs to the selected range. */
function inRange(date, range, day, latestDate) {
  if (day) return date === day;
  if (range === 'all') return true;
  if (latestDate === '') return false;
  // "Last N days" ends at the newest build and counts that day as one.
  if (range === '7d') return date >= shiftDate(latestDate, -6);
  if (range === '30d') return date >= shiftDate(latestDate, -29);
  return date === latestDate;
}

function indexSource(source) {
  const cases = new Map();
  const groups = new Map();
  for (const benchmarkCase of source.cases) {
    cases.set(benchmarkCase.id, benchmarkCase);
    for (const group of benchmarkCase.groups) groups.set(group.id, group);
  }
  return {cases, groups};
}

function alertItem(source, lookups, build, position, comparison) {
  const {series} = comparison;
  const benchmarkCase = lookups.cases.get(series.caseId);
  const group = lookups.groups.get(series.groupId);
  const category = benchmarkCase?.category ?? 'other';
  return {
    key: `${source.id}/${series.id}@${build.id}`,
    status: comparison.status,
    delta: comparison.delta,
    /** Size of the change, whatever its direction; this is what lists sort by. */
    magnitude: Math.abs(comparison.delta ?? 0),
    current: comparison.current,
    baseline: comparison.baseline,
    sourceId: source.id,
    sourceTitle: source.title,
    caseId: series.caseId,
    caseTitle: benchmarkCase?.title ?? series.caseId,
    category,
    categoryTitle: categoryTitle(category),
    groupId: series.groupId,
    groupTitle: group?.title ?? series.groupId,
    groupPath: group?.path ?? series.caseId,
    seriesId: series.id,
    seriesTitle: series.title,
    unit: series.unit,
    direction: series.direction,
    buildId: build.id,
    buildIndex: build.index,
    date: build.date,
    revision: build.revision,
    shortRevision: build.shortRevision,
    runId: build.runId,
    /** References the detail panel needs; nothing here is copied. */
    source,
    series,
    buildPosition: position,
  };
}

/** Worst severity first, then the largest change, then a stable tie-break. */
function sortAlerts(items) {
  return [...items].sort(
    (left, right) =>
      ALERT_STATUSES.indexOf(left.status) - ALERT_STATUSES.indexOf(right.status) ||
      right.magnitude - left.magnitude ||
      compareText(right.date, left.date) ||
      compareText(left.sourceId, right.sourceId) ||
      compareText(left.seriesId, right.seriesId),
  );
}

/**
 * Every alert of every source inside the range, worst first.
 *
 * `date` picks a single day and wins over `range`; without it `range` decides
 * which days take part, defaulting to the newest build date of all sources.
 * A metric the build did not measure is skipped before it is compared, so a
 * full history pass stays cheap.
 */
export function collectAlerts(sources, options = {}) {
  const {range = 'latest', date = ''} = options;
  const latestDate = options.latestDate ?? latestAlertDate(sources);
  const items = [];
  for (const source of sources) {
    const lookups = indexSource(source);
    for (let position = 0; position < source.builds.length; position += 1) {
      const build = source.builds[position];
      if (!inRange(build.date, range, date, latestDate)) continue;
      for (const series of source.series) {
        if (!isFiniteNumber(series.values?.[position])) continue;
        const comparison = compareSeries(series, position);
        if (!ALERT_STATUSES.includes(comparison.status)) continue;
        items.push(alertItem(source, lookups, build, position, comparison));
      }
    }
  }
  return sortAlerts(items);
}

/** Counts per severity. */
export function countAlerts(items) {
  const counts = Object.fromEntries(ALERT_STATUSES.map((status) => [status, 0]));
  for (const item of items) counts[item.status] += 1;
  return counts;
}

/** Alerts grouped by build date, newest date first; the order inside a group is kept. */
export function groupAlertsByDate(items) {
  const groups = new Map();
  for (const item of items) {
    if (!groups.has(item.date)) groups.set(item.date, []);
    groups.get(item.date).push(item);
  }
  return [...groups.entries()]
    .sort((left, right) => compareText(right[0], left[0]))
    .map(([date, group]) => ({date, items: group, counts: countAlerts(group)}));
}

/** Totals per severity, plus the same totals for every source that has alerts. */
export function summarizeAlerts(items) {
  const bySource = new Map();
  for (const item of items) {
    if (!bySource.has(item.sourceId)) {
      bySource.set(item.sourceId, {
        id: item.sourceId,
        title: item.sourceTitle,
        counts: Object.fromEntries(ALERT_STATUSES.map((status) => [status, 0])),
      });
    }
    bySource.get(item.sourceId).counts[item.status] += 1;
  }
  return {
    total: items.length,
    counts: countAlerts(items),
    // By id, so the summary does not depend on which alert came first.
    sources: [...bySource.values()].sort((left, right) => compareText(left.id, right.id)),
  };
}

/**
 * The last `windowSize` builds of one alert's metric, up to and including the
 * build the alert belongs to, each with its own baseline. `value` is `null`
 * for a build that did not measure the metric.
 */
export function alertHistory(item, windowSize = ALERT_HISTORY_WINDOW) {
  const {source, series, buildPosition} = item;
  const limit = Number.isInteger(windowSize) && windowSize > 0 ? windowSize : ALERT_HISTORY_WINDOW;
  const start = Math.max(0, buildPosition - limit + 1);
  const rows = [];
  for (let position = start; position <= buildPosition; position += 1) {
    const comparison = compareSeries(series, position);
    rows.push({
      position,
      buildIndex: source.builds[position].index,
      date: source.builds[position].date,
      revision: source.builds[position].revision,
      shortRevision: source.builds[position].shortRevision,
      value: comparison.current,
      baseline: comparison.baseline,
      delta: comparison.delta,
      status: comparison.status,
    });
  }
  return rows;
}
