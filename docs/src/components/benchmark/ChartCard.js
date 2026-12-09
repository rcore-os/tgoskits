import React from 'react';

import styles from './styles.module.css';
import {SummaryLine} from './Status';
import TrendChart, {SERIES_COLORS} from './TrendChart';
import {
  MAX_CHART_LINES,
  aggregateSeries,
  chartLines,
  compareSeries,
  comparisonsFor,
  directionHint,
  formatUnit,
  summarizeComparisons,
} from '../../lib/benchmark/index.js';
import {chartAnchor} from '../../lib/benchmark/geometry.js';

/**
 * One chart per metric group. A group with more series than a chart can
 * carry is drawn as the mean with its minimum–maximum band instead of one
 * line per series; the table still lists every series. With every series
 * switched off the card keeps its frame and its legend, so a series can be
 * switched back on.
 */
export default function ChartCard({
  group,
  items,
  windowBuilds,
  windowStart,
  currentIndex,
  currentId,
  hidden,
  onToggle,
}) {
  const visible = items.filter((item) => !hidden.has(item.seriesId));

  const windowLength = windowBuilds.length;
  const slice = (values) => values.slice(windowStart, windowStart + windowLength);
  const summary = summarizeComparisons(visible);
  const tooMany = visible.length > MAX_CHART_LINES;
  // A group whose series are repeated samples of one load is always drawn as
  // the mean with its band, however few series it holds.
  const aggregated = group.aggregate === true || tooMany;

  // Every series keeps its colour slot and its hidden flag, so hiding one
  // never recolours the rest and the legend can still list it.
  const series = chartLines(items, hidden, SERIES_COLORS).map((line) => ({
    ...line,
    values: slice(line.values),
  }));

  let lines = [];
  if (aggregated) {
    const values = aggregateSeries(visible.map((item) => item.series));
    const mean = compareSeries(
      {id: `${group.id}|mean`, direction: group.direction, values: values.mean},
      currentIndex,
    );
    // The mean, the minimum and the maximum are three lines; only the mean
    // has a baseline, because only it is one measurement of the load.
    lines = [
      {
        id: `${group.id}|mean`,
        title: '均值',
        color: SERIES_COLORS[0],
        values: slice(values.mean),
        baseline: mean.baseline,
        direction: group.direction,
        hidden: false,
      },
      {
        id: `${group.id}|min`,
        title: '最小',
        color: SERIES_COLORS[1],
        values: slice(values.min),
        baseline: null,
        direction: group.direction,
        hidden: false,
      },
      {
        id: `${group.id}|max`,
        title: '最大',
        color: SERIES_COLORS[2],
        values: slice(values.max),
        baseline: null,
        direction: group.direction,
        hidden: false,
      },
    ];
  } else {
    lines = series.filter((line) => !line.hidden);
  }

  const hint = directionHint(group.direction);
  // Another system's measurement of the same parameter: a reference line in
  // the chart of an aggregated group, or of the one series a chart shows.
  const comparisons = aggregated
    ? comparisonsFor(group.path)
    : lines.flatMap((line) => comparisonsFor(line.id));

  return (
    <article className={styles.chartCard} id={chartAnchor(group.id)} tabIndex={-1}>
      <header className={styles.chartHead}>
        <div>
          <h4 className={styles.chartTitle}>{group.title}</h4>
          <p className={styles.chartMeta}>
            <code>{group.path}</code> · {formatUnit(group.unit)}
            {hint && <> · {hint}</>}
          </p>
        </div>
        <div className={styles.verdict}>
          <SummaryLine summary={summary} />
        </div>
      </header>
      <TrendChart
        builds={windowBuilds}
        lines={lines}
        comparisons={comparisons}
        currentId={currentId}
        unit={group.unit}
        onToggle={aggregated ? undefined : onToggle}
        legendLines={aggregated ? lines : series}
      />
      {aggregated && (
        <p className={styles.chartMeta}>
          {group.aggregate
            ? `该组的 ${visible.length} 条折线是同一负载的重复采样，图表用三条线表示它们的均值、最小值与最大值；逐项数值见表格视图。`
            : `该组有 ${visible.length} 个指标，图表用三条线表示它们的均值、最小值与最大值；逐项数值见表格视图。`}
        </p>
      )}
    </article>
  );
}
