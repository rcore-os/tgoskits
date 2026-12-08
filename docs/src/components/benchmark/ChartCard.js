import React from 'react';

import styles from './styles.module.css';
import {SummaryLine} from './Status';
import TrendChart, {SERIES_COLORS} from './TrendChart';
import {
  MAX_CHART_LINES,
  aggregateSeries,
  chartLines,
  compareSeries,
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
  let band = null;
  if (aggregated) {
    const aggregated = aggregateSeries(visible.map((item) => item.series));
    const mean = compareSeries(
      {id: `${group.id}|mean`, direction: group.direction, values: aggregated.mean},
      currentIndex,
    );
    band = {
      color: SERIES_COLORS[0],
      mean: slice(aggregated.mean),
      min: slice(aggregated.min),
      max: slice(aggregated.max),
      baseline: mean.baseline,
      direction: group.direction,
    };
  } else {
    lines = series.filter((line) => !line.hidden);
  }

  const hint = directionHint(group.direction);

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
        band={band}
        currentId={currentId}
        unit={group.unit}
        onToggle={onToggle}
        legendLines={aggregated ? undefined : series}
      />
      {aggregated && (
        <p className={styles.chartMeta}>
          {group.aggregate
            ? `该组的 ${visible.length} 条折线是同一负载的重复采样，图表显示它们的均值与最小–最大区间；逐项数值见表格视图。`
            : `该组有 ${visible.length} 个指标，图表显示它们的均值与最小–最大区间；逐项数值见表格视图。`}
        </p>
      )}
    </article>
  );
}
