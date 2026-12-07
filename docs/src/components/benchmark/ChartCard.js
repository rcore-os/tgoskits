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
 * line per series; the chips and the table still list every series.
 */
export default function ChartCard({
  group,
  items,
  windowBuilds,
  windowStart,
  currentIndex,
  currentId,
  referenceIds,
  referenceIndices,
  hidden,
  onToggle,
}) {
  const visible = items.filter((item) => !hidden.has(item.seriesId));
  if (visible.length === 0) return null;

  const windowLength = windowBuilds.length;
  const slice = (values) => values.slice(windowStart, windowStart + windowLength);
  const summary = summarizeComparisons(visible);
  const tooMany = visible.length > MAX_CHART_LINES;

  // Every series keeps its colour slot and its hidden flag, so hiding one
  // never recolours the rest and the legend can still list it.
  const series = chartLines(items, hidden, SERIES_COLORS).map((line) => ({
    ...line,
    values: slice(line.values),
  }));

  let lines = [];
  let band = null;
  if (tooMany) {
    const aggregated = aggregateSeries(visible.map((item) => item.series));
    const mean = compareSeries(
      {id: `${group.id}|mean`, direction: group.direction, values: aggregated.mean},
      currentIndex,
      referenceIndices,
    );
    band = {
      color: SERIES_COLORS[0],
      mean: slice(aggregated.mean),
      min: slice(aggregated.min),
      max: slice(aggregated.max),
      baseline: mean.baseline,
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
        referenceIds={referenceIds}
        unit={group.unit}
        onToggle={onToggle}
        legendLines={tooMany ? undefined : series}
      />
      {tooMany && (
        <p className={styles.chartMeta}>
          该组有 {visible.length} 个指标，图表显示它们的均值与最小–最大区间；逐项数值见上方胶囊和表格视图。
        </p>
      )}
    </article>
  );
}
