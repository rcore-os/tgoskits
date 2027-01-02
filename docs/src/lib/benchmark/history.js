/**
 * Normalize the published `history.json` into the shape the page renders.
 *
 * The file stores one array of nightly entries per source:
 *
 *   {"axvisor": [{"date", "revision", "run_id"?, "metrics": [{name, unit, value}]}]}
 *
 * A metric name is a path: the first segment is the case, the last segment is
 * the series label and everything between them is the chart group. The unit
 * splits a group, because one chart can only show one unit.
 *
 * Starry builds may also publish a same-round Linux measurement named
 * `linux/<name>`. It is paired with the original metric only when both appear
 * in the same history entry, and stays attached to that series as comparison
 * data instead of becoming a case, series or alert of its own.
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

export const SOURCE_TITLES = {axvisor: 'AxVisor', starry: 'Starry', arceos: 'ArceOS'};

const isFiniteNumber = (value) => typeof value === 'number' && Number.isFinite(value);

/**
 * Show a published unit as another one: the unit becomes the displayed one
 * and every value is scaled, so charts, tables, alerts and exports all speak
 * the same unit.
 */
function convertUnits(unitsByName, valuesByName) {
  for (const [name, unit] of unitsByName) {
    const conversion = UNIT_CONVERSIONS[unit];
    if (!conversion) continue;
    unitsByName.set(name, conversion.unit);
    const values = valuesByName.get(name);
    if (!values) continue;
    for (let index = 0; index < values.length; index += 1) {
      // Rounded, so a scaled value does not carry float noise into ratios.
      if (isFiniteNumber(values[index])) {
        values[index] = Number((values[index] * conversion.factor).toFixed(6));
      }
    }
  }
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

const IVSHMEM_LATENCY = /^ivshmem-latency\/roundtrip\/(min|avg|p50|p95|p99|max)$/;
const RR_LOAD_NS = 'component-bench/ax_sched_rr_dynamic_load_to_ready_median_ns';
const RR_LOAD_US = 'component-bench/ax_sched_rr_dynamic_load_to_ready_median_us';
const COMPONENT_DYNAMIC_US =
  /^component-bench\/ax_(sched_rr|timer_list|memory_set|io|cpumask)_dynamic_(load|init|load_to_ready)_median_us$/;
const LINUX_METRIC_PREFIX = 'linux/';

function readMetrics(entry, sourceId) {
  const values = new Map();
  const units = new Map();
  const names = [];
  const linuxValues = new Map();
  const linuxUnits = new Map();
  const allowsLinux = sourceId === 'starry';
  for (const metric of entry.metrics) {
    if (metric === null || typeof metric !== 'object') continue;
    let {name, unit, value} = metric;
    if (typeof name !== 'string' || name === '' || !isFiniteNumber(value)) continue;
    const isLinux = allowsLinux && name.startsWith(LINUX_METRIC_PREFIX);
    if (isLinux) {
      name = name.slice(LINUX_METRIC_PREFIX.length);
      if (name === '') continue;
    }
    const targetValues = isLinux ? linuxValues : values;
    const targetUnits = isLinux ? linuxUnits : units;
    // The original latency series used the same names for ns and us.
    // Normalize each reading before the first build sets the series unit.
    if (sourceId === 'axvisor' && IVSHMEM_LATENCY.test(name)) {
      if (value <= 0 || (unit !== 'ns' && unit !== 'us')) continue;
      if (unit === 'ns') {
        if (!Number.isSafeInteger(value) || targetValues.has(name)) continue;
        value /= 1000;
        unit = 'us';
      }
    }
    // Merge the old RR load metric before grouping by name across builds.
    // A native μs record takes precedence over its legacy alias in the same build.
    if (name === RR_LOAD_NS) {
      if (
        unit !== 'ns' ||
        !Number.isSafeInteger(value) ||
        value <= 0 ||
        targetValues.has(RR_LOAD_US)
      ) {
        continue;
      }
      name = RR_LOAD_US;
      unit = 'μs';
      value /= 1000;
    } else if (COMPONENT_DYNAMIC_US.test(name)) {
      // Zero initialization time is valid at the clock's resolution.
      if (unit !== 'μs' || value < 0 || (value === 0 && !name.endsWith('_init_median_us'))) continue;
    } else if (name === 'component-bench/component_load_to_ready_median_ns') {
      // Simulated loads did not execute a component.
      continue;
    }
    // A disabled case is not measured any more, so its metrics never enter the
    // normalized data: no series, no group, no case, no CSV row.
    if (caseDefinition(name.split('/')[0])?.disabled === true) continue;
    if (!isLinux && !values.has(name)) names.push(name);
    targetValues.set(name, value);
    if (typeof unit === 'string' && unit !== '' && !targetUnits.has(name)) {
      targetUnits.set(name, unit);
    }
  }
  if (allowsLinux) {
    // A Linux value without the original Starry metric in the same entry has
    // no trustworthy comparison partner, so it is ignored.
    for (const name of [...linuxValues.keys()]) {
      if (values.has(name)) continue;
      linuxValues.delete(name);
      linuxUnits.delete(name);
    }
  }
  return {names, units, values, linuxValues, linuxUnits};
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
  const valuesByName = new Map();
  const unitsByName = new Map();
  const linuxValuesByName = new Map();
  const linuxUnitsByName = new Map();
  for (const {entry, id, revision, runId} of sorted) {
    const {names, units, values, linuxValues, linuxUnits} = readMetrics(entry, sourceId);
    const index = builds.length;
    builds.push({
      id,
      index: index + 1,
      date: entry.date,
      revision,
      shortRevision: revision.slice(0, 7),
      runId,
      metricCount: names.length,
      names,
    });
    for (const name of names) {
      if (!valuesByName.has(name)) {
        valuesByName.set(name, new Array(index).fill(null));
        unitsByName.set(name, units.get(name) ?? '');
      }
      valuesByName.get(name)[index] = values.get(name);
    }
    for (const [name, value] of linuxValues) {
      if (!linuxValuesByName.has(name)) {
        linuxValuesByName.set(name, new Array(index).fill(null));
        linuxUnitsByName.set(name, linuxUnits.get(name) ?? '');
      }
      const aligned = linuxValuesByName.get(name);
      while (aligned.length < index) aligned.push(null);
      aligned[index] = value;
    }
  }
  // A series that first appeared in a later build keeps explicit nulls for
  // the earlier builds instead of array holes.
  for (const values of valuesByName.values()) {
    for (let index = values.length; index < builds.length; index += 1) values[index] = null;
  }
  for (const values of linuxValuesByName.values()) {
    for (let index = 0; index < builds.length; index += 1) {
      if (values[index] === undefined) values[index] = null;
    }
  }

  convertUnits(unitsByName, valuesByName);
  convertUnits(linuxUnitsByName, linuxValuesByName);

  // Series order follows the newest build first, so the page shows the current
  // metric order and appends metrics that only older builds measured.
  const order = [];
  const seen = new Set();
  for (let index = builds.length - 1; index >= 0; index -= 1) {
    for (const name of builds[index].names) {
      if (seen.has(name)) continue;
      seen.add(name);
      order.push(name);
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
  for (const name of order) {
    const {path} = splitMetricName(name);
    const baseId = `${path}|${unitsByName.get(name) ?? ''}`;
    sizeByGroup.set(baseId, (sizeByGroup.get(baseId) ?? 0) + 1);
  }

  for (const name of order) {
    const {caseId, label, path, subPath} = splitMetricName(name);
    const unit = unitsByName.get(name) ?? '';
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

    const entry = {
      id: name,
      source: sourceId,
      caseId,
      groupId,
      label,
      title: seriesLabel(label),
      unit,
      direction,
      values: valuesByName.get(name),
    };
    const linuxValues = linuxValuesByName.get(name);
    if (linuxValues && linuxUnitsByName.get(name) === unit) {
      entry.linux = {
        id: `${LINUX_METRIC_PREFIX}${name}`,
        unit,
        values: linuxValues,
      };
    }
    series.push(entry);
    seriesById.set(name, entry);
    group.seriesIds.push(name);
    benchmarkCase.seriesIds.push(name);
  }

  return {
    id: sourceId,
    title: SOURCE_TITLES[sourceId] ?? sourceId,
    builds,
    series,
    seriesById,
    cases: [...cases.values()].sort((left, right) => compareCaseIds(left.id, right.id)),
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
