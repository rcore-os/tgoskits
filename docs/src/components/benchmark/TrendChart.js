import React, {useCallback, useEffect, useMemo, useRef, useState} from 'react';

import styles from './styles.module.css';
import {
  formatNumber,
  formatPercent,
  formatTick,
  formatValue,
  niceScale,
} from '../../lib/benchmark/index.js';
import {isFiniteNumber, linePath} from '../../lib/benchmark/geometry.js';

export const SERIES_COLORS = [
  'var(--bench-series-1)',
  'var(--bench-series-2)',
  'var(--bench-series-3)',
  'var(--bench-series-4)',
  'var(--bench-series-5)',
  'var(--bench-series-6)',
  'var(--bench-series-7)',
  'var(--bench-series-8)',
];

const MARGIN = {top: 20, right: 16, bottom: 42, left: 52};
const COMMIT_BASE = 'https://github.com/rcore-os/tgoskits/commit/';

/** A reference value keeps the precision of the report it comes from. */
const comparisonText = (value, unit) =>
  unit === '×' ? formatValue(value, unit) : formatNumber(value, 3);

/**
 * One reference line per measurement of another system: a single value, or
 * the mean, the minimum and the maximum when the report gives a range.
 */
function comparisonLines(comparisons) {
  return comparisons.flatMap((comparison) => {
    const hasRange =
      isFiniteNumber(comparison.min) && isFiniteNumber(comparison.max);
    if (!hasRange) {
      return [
        {
          key: comparison.id,
          title: comparison.title,
          value: comparison.value,
          note: comparison.note,
          source: comparison.source,
        },
      ];
    }
    return [
      {key: `${comparison.id}-min`, title: `${comparison.title} 最小`, value: comparison.min},
      {key: `${comparison.id}-mean`, title: `${comparison.title} 均值`, value: comparison.value},
      {key: `${comparison.id}-max`, title: `${comparison.title} 最大`, value: comparison.max},
    ].map((line) => ({...line, note: comparison.note, source: comparison.source}));
  });
}

/**
 * A point is worse than the baseline when it sits on the bad side of it in the
 * direction of the metric. A metric without a direction never counts, and a
 * point equal to the baseline is not worse.
 */
function isWorseThanBaseline(value, baseline, direction) {
  if (!isFiniteNumber(value) || !isFiniteNumber(baseline)) return false;
  if (direction === 'higher') return value < baseline;
  if (direction === 'lower') return value > baseline;
  return false;
}

/**
 * Trend chart for one group of series over a window of builds.
 *
 * `lines` are the drawn `{id, title, color, values, direction, baseline,
 * hidden}` with values aligned to `builds`. `legendLines` defaults to `lines`
 * and may list more series, so a hidden series can still be switched back on
 * from the legend.
 *
 * Every line carries its own baseline, drawn as a dashed horizontal line in
 * the colour of the line and labelled with its value, and the points that are
 * worse than it are marked in red. `comparisons` are measurements of other
 * systems, drawn as solid reference lines. A line marked `linux` is the
 * same-round Linux measurement drawn dashed, without a Starry baseline or
 * regression colouring. With every line switched off the frame, the axes and
 * the legend stay, so a series can be switched back on.
 */
export default function TrendChart({
  builds,
  lines,
  comparisons = [],
  currentId,
  unit,
  height = 240,
  onToggle,
  legendLines,
}) {
  const containerRef = useRef(null);
  const svgRef = useRef(null);
  const [width, setWidth] = useState(640);
  const [active, setActive] = useState(null);

  useEffect(() => {
    const node = containerRef.current;
    if (!node || typeof ResizeObserver === 'undefined') return undefined;
    const observer = new ResizeObserver((entries) => {
      const next = Math.round(entries[0].contentRect.width);
      if (next > 0) setWidth(next);
    });
    observer.observe(node);
    return () => observer.disconnect();
  }, []);

  const count = builds.length;
  const plotWidth = Math.max(60, width - MARGIN.left - MARGIN.right);
  const plotHeight = Math.max(60, height - MARGIN.top - MARGIN.bottom);
  const bottom = MARGIN.top + plotHeight;

  const xAt = useCallback(
    (index) =>
      count <= 1 ? MARGIN.left + plotWidth / 2 : MARGIN.left + (index / (count - 1)) * plotWidth,
    [count, plotWidth],
  );

  const allLines = legendLines ?? lines;
  const allHidden = lines.length === 0;
  const references = useMemo(() => comparisonLines(comparisons), [comparisons]);

  const scale = useMemo(() => {
    const values = [];
    const push = (value) => {
      if (isFiniteNumber(value)) values.push(value);
    };
    for (const line of lines) {
      for (const value of line.values) push(value);
      // The baseline is drawn, so it has to fit inside the axis as well.
      push(line.baseline);
    }
    // A reference line has to fit inside the axis as well.
    for (const reference of references) push(reference.value);
    if (values.length === 0) {
      // Every line is switched off: keep the range of all of them, so the
      // frame does not jump when the last line is hidden.
      for (const line of allLines) {
        for (const value of line.values) push(value);
        push(line.baseline);
      }
    }
    if (values.length === 0) return null;
    return niceScale(Math.min(...values), Math.max(...values), 5);
  }, [lines, allLines, references]);

  const yAt = useCallback(
    (value) => {
      if (!scale) return MARGIN.top + plotHeight / 2;
      const span = scale.max - scale.min || 1;
      return MARGIN.top + (1 - (value - scale.min) / span) * plotHeight;
    },
    [scale, plotHeight],
  );

  const currentIndex = builds.findIndex((build) => build.id === currentId);

  const xLabels = useMemo(() => {
    if (count === 0) return [];
    const maxLabels = Math.max(2, Math.floor(plotWidth / 76));
    const step = Math.max(1, Math.ceil(count / maxLabels));
    const indices = [];
    for (let index = 0; index < count; index += step) indices.push(index);
    const last = count - 1;
    if (indices[indices.length - 1] !== last) {
      // Drop the previous label when the final one would overlap it.
      if (indices.length > 1 && xAt(last) - xAt(indices[indices.length - 1]) < 64) indices.pop();
      indices.push(last);
    }
    return indices;
  }, [count, plotWidth, xAt]);

  const indexFromClientX = (clientX) => {
    const svg = svgRef.current;
    if (!svg || count === 0) return null;
    const x = clientX - svg.getBoundingClientRect().left;
    if (count === 1) return 0;
    const ratio = (x - MARGIN.left) / plotWidth;
    return Math.max(0, Math.min(count - 1, Math.round(ratio * (count - 1))));
  };

  const handleKeyDown = (event) => {
    if (event.key === 'ArrowLeft') {
      event.preventDefault();
      setActive((value) => Math.max(0, (value ?? Math.max(currentIndex, 0)) - 1));
    } else if (event.key === 'ArrowRight') {
      event.preventDefault();
      setActive((value) => Math.min(count - 1, (value ?? Math.max(currentIndex, 0)) + 1));
    } else if (event.key === 'Escape') {
      setActive(null);
    }
  };

  const activeBuild = active === null ? null : builds[active];
  const rows = [];
  if (activeBuild) {
    for (const line of lines) {
      rows.push({
        key: line.id,
        title: line.title,
        color: line.color,
        value: line.values[active],
        baseline: line.baseline,
        linux: line.linux,
      });
    }
    for (const reference of references) {
      rows.push({
        key: `compare-${reference.key}`,
        title: `${reference.title}（对比）`,
        color: 'var(--bench-compare)',
        value: reference.value,
        baseline: null,
        compare: true,
      });
    }
  }

  const description = `${count} 次构建的趋势图，最新值 ${
    allLines[0] ? formatValue(allLines[0].values[count - 1], unit) : '—'
  }`;

  const renderPoints = (values, color, baseline, direction, keyPrefix, linux = false) =>
    values.map((value, index) => {
      if (!isFiniteNumber(value)) return null;
      const worse = isWorseThanBaseline(value, baseline, direction);
      return (
        <circle
          key={`${keyPrefix}-${index}`}
          className={linux ? styles.linuxPoint : worse ? styles.pointBelow : styles.point}
          cx={xAt(index)}
          cy={yAt(value)}
          r={index === currentIndex ? 4 : index === active ? 3.5 : 2.5}
          style={linux || worse ? undefined : {fill: color}}
        />
      );
    });

  return (
    <div
      className={styles.chart}
      ref={containerRef}
      tabIndex={0}
      role="group"
      aria-label={description}
      onKeyDown={handleKeyDown}
      onFocus={() => setActive((value) => value ?? Math.max(currentIndex, 0))}
      onBlur={() => setActive(null)}
      onPointerMove={(event) => setActive(indexFromClientX(event.clientX))}
      onPointerLeave={() => setActive(null)}>
      {!scale ? (
        <div className={styles.chartEmpty}>所选构建范围内没有数据</div>
      ) : (
        <svg
          className={styles.chartSvg}
          ref={svgRef}
          viewBox={`0 0 ${width} ${height}`}
          aria-hidden="true">
          {scale.ticks.map((tick) => (
            <g key={tick}>
              <line
                className={styles.gridLine}
                x1={MARGIN.left}
                x2={MARGIN.left + plotWidth}
                y1={yAt(tick)}
                y2={yAt(tick)}
              />
              <text
                className={styles.axisLabel}
                x={MARGIN.left - 8}
                y={yAt(tick)}
                textAnchor="end"
                dominantBaseline="middle">
                {formatTick(tick, unit)}
              </text>
            </g>
          ))}
          <line
            className={styles.axisLine}
            x1={MARGIN.left}
            x2={MARGIN.left + plotWidth}
            y1={bottom}
            y2={bottom}
          />
          {xLabels.map((index) => (
            <g key={builds[index].id} transform={`translate(${xAt(index)} ${bottom + 15})`}>
              <text className={styles.xIndex} textAnchor="middle">
                #{builds[index].index}
              </text>
              <text className={styles.axisLabel} textAnchor="middle" y={14}>
                {builds[index].date.slice(5)}
              </text>
            </g>
          ))}
          {currentIndex >= 0 && (
            <>
              <line
                className={styles.currentMarker}
                x1={xAt(currentIndex)}
                x2={xAt(currentIndex)}
                y1={MARGIN.top}
                y2={bottom}
              />
              <text
                className={styles.markerLabel}
                data-kind="current"
                x={xAt(currentIndex) - 4}
                y={MARGIN.top - 6}
                textAnchor="end">
                当前
              </text>
            </>
          )}
          {lines.map((line) =>
            isFiniteNumber(line.baseline) ? (
              <g key={`baseline-${line.id}`}>
                <line
                  className={styles.baselineLine}
                  x1={MARGIN.left}
                  x2={MARGIN.left + plotWidth}
                  y1={yAt(line.baseline)}
                  y2={yAt(line.baseline)}
                  style={{stroke: line.color}}
                />
                <text
                  className={styles.baselineLabel}
                  x={MARGIN.left + 4}
                  y={yAt(line.baseline) - 5}
                  style={{fill: line.color}}>
                  基线 {formatValue(line.baseline, unit)}
                </text>
              </g>
            ) : null,
          )}
          {references.map((reference) => (
            <g key={`compare-${reference.key}`}>
              <line
                className={styles.compareLine}
                x1={MARGIN.left}
                x2={MARGIN.left + plotWidth}
                y1={yAt(reference.value)}
                y2={yAt(reference.value)}
              />
              <text
                className={styles.compareLabel}
                x={MARGIN.left + plotWidth - 4}
                y={yAt(reference.value) - 5}
                textAnchor="end">
                {reference.title} {comparisonText(reference.value, unit)}
              </text>
            </g>
          ))}
          {lines.map((line) => (
            <g key={line.id}>
              <path
                className={line.linux ? `${styles.line} ${styles.linuxLine}` : styles.line}
                d={linePath(line.values, xAt, yAt)}
                style={{stroke: line.color}}
              />
              {renderPoints(
                line.values,
                line.color,
                line.baseline,
                line.direction,
                line.id,
                line.linux,
              )}
            </g>
          ))}
          {active !== null && (
            <line
              className={styles.crosshair}
              x1={xAt(active)}
              x2={xAt(active)}
              y1={MARGIN.top}
              y2={bottom}
            />
          )}
        </svg>
      )}
      {allHidden && scale && <p className={styles.chartHint}>已在图例中取消全部指标</p>}
      {activeBuild && rows.length > 0 && (
        <div
          className={styles.tooltip}
          data-side={xAt(active) > width * 0.6 ? 'left' : 'right'}
          style={{left: `${xAt(active)}px`}}>
          <div className={styles.tooltipHead}>
            <strong>#{activeBuild.index}</strong>
            <span>{activeBuild.date}</span>
            <a href={`${COMMIT_BASE}${activeBuild.revision}`} target="_blank" rel="noreferrer">
              {activeBuild.shortRevision}
            </a>
            {activeBuild.id === currentId && <span className={styles.tag} data-kind="current">当前</span>}
          </div>
          <div className={styles.tooltipRows}>
            {rows.map((row) => (
              <div className={styles.tooltipRow} key={row.key}>
                <span
                  className={row.linux ? styles.swatchLinux : styles.swatch}
                  style={row.linux ? undefined : {background: row.color}}
                />
                <span className={styles.tooltipName}>{row.title}</span>
                <span>{row.compare ? comparisonText(row.value, unit) : formatValue(row.value, unit)}</span>
                <span className={styles.tooltipDelta}>
                  {isFiniteNumber(row.value) && isFiniteNumber(row.baseline) && row.baseline !== 0
                    ? formatPercent((row.value - row.baseline) / Math.abs(row.baseline))
                    : ''}
                </span>
              </div>
            ))}
          </div>
        </div>
      )}
      <div className={styles.legendBar}>
        {allLines.map((line) => {
          const toggleable = onToggle && line.toggleable !== false;
          const swatch = line.linux ? styles.swatchLinux : styles.swatch;
          const swatchStyle = line.linux ? undefined : {background: line.color};
          return toggleable ? (
            <button
              key={line.id}
              type="button"
              className={styles.legendButton}
              aria-pressed={!line.hidden}
              title={line.hidden ? '在图表中显示该指标' : '在图表中隐藏该指标'}
              onClick={() => onToggle(line.id)}>
              <span className={swatch} style={swatchStyle} />
              {line.title}
            </button>
          ) : (
            <span
              key={line.id}
              className={`${styles.legendButton} ${styles.legendStatic}`}
              data-hidden={line.hidden ? 'true' : undefined}
              title={
                line.linux
                  ? '同一构建的 Linux 实测对照，不计入 Starry 基线或告警'
                  : undefined
              }>
              <span className={swatch} style={swatchStyle} />
              {line.title}
            </span>
          );
        })}
        <span className={styles.legendNote}>
          <span className={styles.swatchDashed} />
          虚线 = 基线
        </span>
        <span className={styles.legendNote}>
          <span className={styles.swatchDot} />
          红点 = 劣于基线
        </span>
        {references.map((reference) => (
          <span
            className={styles.legendNote}
            key={`legend-${reference.key}`}
            title={[reference.note, reference.source].filter(Boolean).join(' · ')}>
            <span className={styles.swatchCompare} />
            {reference.title} = {comparisonText(reference.value, unit)}
          </span>
        ))}
      </div>
    </div>
  );
}
