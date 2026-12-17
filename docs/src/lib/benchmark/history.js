/**
 * Normalize the published `history.json` into the shape the page renders.
 *
 * The file stores one array of nightly entries per source:
 *
 *   {"axvisor": [{"date", "revision", "run_id"?, "metrics": [{name, unit, value, verified?}]}]}
 *
 * A metric name is a path: the first segment is the case, the last segment is
 * the series label and everything between them is the chart group. The unit
 * splits a group, because one chart can only show one unit. After any catalog
 * conversion, the same metric name in different displayed units stays
 * separate, so a historical unit change never mixes values in one chart.
 *
 * Historical `virtio-net-iperf3` entries are only valid when the report marks
 * them `verified: true`; unverified entries are withheld and recorded on the
 * source so the page can explain the omission.
 *
 * One metric per chart: a path and unit that hold more than one series give
 * every series a chart of its own, so a chart only ever compares the same
 * metric across systems. A case marked `aggregate` in the catalog keeps its
 * repeated samples in one chart, and a case marked `disabled` contributes no
 * metric at all.
 */

import {
  UNIT_CONVERSIONS,
  aggregatesSeries,
  caseCategory,
  caseDefinition,
  caseDescription,
  caseTitle,
  compareCaseIds,
  directionOf,
  groupDetails,
  groupTitle,
  seriesLabel,
} from './catalog.js';

export const SOURCE_TITLES = {axvisor: 'AxVisor', starry: 'StarryOS'};
export const UNVERIFIED_IPERF3_NOTE = '历史 iperf3 结果缺少完整复核证据，未作为有效成绩展示。';

const IPERF3_METRIC_PREFIX = 'virtio-net-iperf3';

const isFiniteNumber = (value) => typeof value === 'number' && Number.isFinite(value);
const metricKey = (name, unit) => `${name}\u0000${unit}`;

function isUnverifiedIperf3Metric(metric) {
  const {name} = metric;
  if (typeof name !== 'string') return false;
  if (name !== IPERF3_METRIC_PREFIX && !name.startsWith(`${IPERF3_METRIC_PREFIX}/`)) {
    return false;
  }
  return metric.verified !== true;
}

function compareText(left, right) {
  if (left === right) return 0;
  return left < right ? -1 : 1;
}

function isEntry(entry) {
  return (
    entry !== null &&
    typeof entry === 'object' &&
    typeof entry.date === 'string' &&
    Array.isArray(entry.metrics)
  );
}

function readMetrics(entry) {
  const values = new Map();
  const keys = [];
  let hasUnverifiedIperf3 = false;
  for (const metric of entry.metrics) {
    if (metric === null || typeof metric !== 'object') continue;
    if (isUnverifiedIperf3Metric(metric)) {
      hasUnverifiedIperf3 = true;
      continue;
    }
    const {name, unit, value} = metric;
    if (typeof name !== 'string' || name === '' || !isFiniteNumber(value)) continue;
    // A disabled case is not measured any more, so its metrics never enter the
    // normalized data: no series, no group, no case, no CSV row.
    if (caseDefinition(name.split('/')[0])?.disabled === true) continue;

    const publishedUnit = typeof unit === 'string' ? unit : '';
    const conversion = UNIT_CONVERSIONS[publishedUnit];
    const displayUnit = conversion?.unit ?? publishedUnit;
    // Rounded, so a scaled value does not carry float noise into ratios.
    const displayValue = conversion
      ? Number((value * conversion.factor).toFixed(6))
      : value;
    const key = metricKey(name, displayUnit);
    if (!values.has(key)) keys.push({key, name, unit: displayUnit});
    values.set(key, displayValue);
  }
  return {keys, values, hasUnverifiedIperf3};
}

function readRunId(entry) {
  const runId = entry.run_id;
  if (Number.isSafeInteger(runId) && runId > 0) return String(runId);
  if (typeof runId !== 'string' || !/^\d+$/.test(runId)) return null;
  return runId.replace(/^0+/, '') || null;
}

function makeBuildId(date, revision, taken) {
  const base = `${date}~${revision.slice(0, 7)}`;
  if (!taken.has(base)) return base;
  let suffix = 2;
  while (taken.has(`${base}-${suffix}`)) suffix += 1;
  return `${base}-${suffix}`;
}

function splitMetricName(name) {
  const segments = name.split('/');
  const caseId = segments[0];
  const label = segments[segments.length - 1];
  const groupSegments = segments.slice(0, -1);
  const path = groupSegments.length > 0 ? groupSegments.join('/') : caseId;
  return {caseId, label, path, subPath: groupSegments.slice(1).join('/')};
}

function buildSource(sourceId, entries) {
  const sorted = entries.filter(isEntry).map((entry) => ({
    entry,
    revision: String(entry.revision ?? ''),
    runId: readRunId(entry),
  }));

  // Assign link keys in the original date/revision order so collision suffixes
  // still point to the same builds after chronological reordering.
  const takenIds = new Set();
  sorted.sort((left, right) =>
    compareText(left.entry.date, right.entry.date) || compareText(left.revision, right.revision),
  );
  for (const build of sorted) {
    build.id = makeBuildId(build.entry.date, build.revision, takenIds);
    takenIds.add(build.id);
  }

  sorted.sort((left, right) => {
    const byDate = compareText(left.entry.date, right.entry.date);
    if (byDate !== 0) return byDate;
    if (left.runId === right.runId) return compareText(left.revision, right.revision);
    // Unknown IDs go first for compatibility, not because their chronology is known.
    if (left.runId === null) return -1;
    if (right.runId === null) return 1;
    return left.runId.length - right.runId.length || compareText(left.runId, right.runId);
  });

  const builds = [];
  const metricsByKey = new Map();
  const buildMetricKeys = [];
  let hasUnverifiedIperf3 = false;
  for (const {entry, id, revision, runId} of sorted) {
    const {
      keys,
      values,
      hasUnverifiedIperf3: unverifiedIperf3,
    } = readMetrics(entry);
    if (unverifiedIperf3) hasUnverifiedIperf3 = true;
    const index = builds.length;
    builds.push({
      id,
      index: index + 1,
      date: entry.date,
      revision,
      shortRevision: revision.slice(0, 7),
      runId,
      metricCount: keys.length,
      names: keys.map(({name}) => name),
    });
    buildMetricKeys.push(keys.map(({key}) => key));
    for (const {key, name, unit} of keys) {
      if (!metricsByKey.has(key)) {
        metricsByKey.set(key, {
          name,
          unit,
          values: new Array(index).fill(null),
        });
      }
      metricsByKey.get(key).values[index] = values.get(key);
    }
  }
  // A series that first appeared in a later build keeps explicit nulls for
  // the earlier builds instead of array holes.
  for (const metric of metricsByKey.values()) {
    for (let index = metric.values.length; index < builds.length; index += 1) {
      metric.values[index] = null;
    }
  }

  // Keep the published metric name as the series id unless the same name
  // exists in more than one unit; those need distinct ids to coexist.
  const unitsByName = new Map();
  for (const {name, unit} of metricsByKey.values()) {
    if (!unitsByName.has(name)) unitsByName.set(name, new Set());
    unitsByName.get(name).add(unit);
  }
  const seriesIdByKey = new Map();
  for (const [key, {name, unit}] of metricsByKey) {
    seriesIdByKey.set(
      key,
      unitsByName.get(name).size > 1 ? `${name}|${unit}` : name,
    );
  }

  // Series order follows the newest build first, so the page shows the current
  // metric order and appends metrics that only older builds measured.
  const order = [];
  const seen = new Set();
  for (let index = builds.length - 1; index >= 0; index -= 1) {
    for (const key of buildMetricKeys[index]) {
      if (seen.has(key)) continue;
      seen.add(key);
      order.push(key);
    }
  }

  const cases = new Map();
  const groups = new Map();
  const series = [];
  const seriesById = new Map();

  // How many series every path and unit hold. A group that really carries more
  // than one series gives every series a chart of its own, so a single-series
  // group keeps its id and its title.
  const sizeByGroup = new Map();
  for (const key of order) {
    const metric = metricsByKey.get(key);
    const {path} = splitMetricName(metric.name);
    const baseId = `${path}|${metric.unit}`;
    sizeByGroup.set(baseId, (sizeByGroup.get(baseId) ?? 0) + 1);
  }

  for (const key of order) {
    const metric = metricsByKey.get(key);
    const {caseId, label, path, subPath} = splitMetricName(metric.name);
    const unit = metric.unit;
    const baseId = `${path}|${unit}`;
    // Repeated samples of one load are the only series that stay together.
    const split = !aggregatesSeries(caseId) && (sizeByGroup.get(baseId) ?? 0) > 1;
    const groupId = split ? `${baseId}|${label}` : baseId;
    const direction = directionOf(unit);

    let benchmarkCase = cases.get(caseId);
    if (!benchmarkCase) {
      benchmarkCase = {
        id: caseId,
        source: sourceId,
        title: caseTitle(caseId),
        description: caseDescription(caseId),
        category: caseCategory(caseId),
        groups: [],
        seriesIds: [],
      };
      cases.set(caseId, benchmarkCase);
    }

    let group = groups.get(groupId);
    if (!group) {
      const title = groupTitle(caseId, subPath);
      group = {
        id: groupId,
        caseId,
        path,
        subPath,
        title: split ? `${title} · ${seriesLabel(label)}` : title,
        details: groupDetails(caseId, subPath),
        unit,
        direction,
        aggregate: aggregatesSeries(caseId),
        seriesIds: [],
      };
      groups.set(groupId, group);
      benchmarkCase.groups.push(group);
    }

    const seriesId = seriesIdByKey.get(key);
    const entry = {
      id: seriesId,
      source: sourceId,
      caseId,
      groupId,
      label,
      title: seriesLabel(label),
      unit,
      direction,
      values: metric.values,
    };
    series.push(entry);
    seriesById.set(seriesId, entry);
    group.seriesIds.push(seriesId);
    benchmarkCase.seriesIds.push(seriesId);
  }

  return {
    id: sourceId,
    title: SOURCE_TITLES[sourceId] ?? sourceId,
    builds,
    series,
    seriesById,
    cases: [...cases.values()].sort((left, right) => compareCaseIds(left.id, right.id)),
    hasUnverifiedIperf3,
  };
}

/**
 * Turn the raw history into one normalized source per benchmark source.
 * A legacy top-level array is read as AxVisor history, like the Python side.
 */
export function normalizeHistory(raw) {
  const object = Array.isArray(raw) ? {axvisor: raw} : raw;
  if (object === null || typeof object !== 'object') {
    throw new Error('history.json must contain a source history object');
  }
  const sources = [];
  for (const [sourceId, entries] of Object.entries(object)) {
    if (!Array.isArray(entries) || entries.length === 0) continue;
    const source = buildSource(sourceId, entries);
    if (source.builds.length > 0) sources.push(source);
  }
  return sources;
}

export function sourceTitle(sourceId) {
  return SOURCE_TITLES[sourceId] ?? sourceId;
}

export function buildLabel(build) {
  return `#${build.index} · ${build.date} · ${build.shortRevision}`;
}

export function findBuild(source, buildId) {
  if (!buildId) return null;
  return source.builds.find((build) => build.id === buildId) ?? null;
}

export function buildIndex(source, buildId) {
  return source.builds.findIndex((build) => build.id === buildId);
}
