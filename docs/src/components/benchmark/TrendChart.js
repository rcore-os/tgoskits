import React, {useCallback, useEffect, useMemo, useRef, useState} from 'react';

import styles from './styles.module.css';
import {formatPercent, formatTick, formatValue, niceScale} from '../../lib/benchmark/index.js';
import {bandPath, isFiniteNumber, linePath} from '../../lib/benchmark/geometry.js';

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

/**
 * Trend chart for one group of series over a window of builds.
 *
 * `lines` are the drawn `{id, title, color, values, baseline, hidden}` with
 * values aligned to `builds`. `legendLines` defaults to `lines` and may list
 * more series, so a hidden series can still be switched back on from the
 * legend. `band` replaces the lines with an aggregated
 * `{color, mean, min, max, baseline}` when a group has too many series to
 * read as lines. The current build and the reference builds are marked so a
 * comparison is visible without reading the tooltip.
 */
export default function TrendChart({
  builds,
  lines,
  band,
  currentId,
  referenceIds,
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

  const scale = useMemo(() => {
    const values = [];
    for (const line of lines) {
      for (const value of line.values) if (isFiniteNumber(value)) values.push(value);
    }
    if (band) {
      for (const value of band.min) if (isFiniteNumber(value)) values.push(value);
      for (const value of band.max) if (isFiniteNumber(value)) values.push(value);
    }
    if (values.length === 0) return null;
    return niceScale(Math.min(...values), Math.max(...values), 5);
  }, [lines, band]);

  const yAt = useCallback(
    (value) => {
      if (!scale) return MARGIN.top + plotHeight / 2;
      const span = scale.max - scale.min || 1;
      return MARGIN.top + (1 - (value - scale.min) / span) * plotHeight;
    },
    [scale, plotHeight],
  );

  const currentIndex = builds.findIndex((build) => build.id === currentId);
  const referenceIndices = useMemo(
    () =>
      builds
        .map((build, index) => (referenceIds.includes(build.id) ? index : -1))
        .filter((index) => index >= 0),
    [builds, referenceIds],
  );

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
      rows.push({key: line.id, title: line.title, color: line.color, value: line.values[active], baseline: line.baseline});
    }
    if (band) {
      rows.push({key: 'mean', title: '均值', color: band.color, value: band.mean[active], baseline: band.baseline});
      rows.push({key: 'min', title: '最小', color: band.color, value: band.min[active], baseline: null});
      rows.push({key: 'max', title: '最大', color: band.color, value: band.max[active], baseline: null});
    }
  }

  const rangeStart = referenceIndices.length > 1 ? Math.min(...referenceIndices) : null;
  const rangeEnd = referenceIndices.length > 1 ? Math.max(...referenceIndices) : null;
  const singleReference = referenceIndices.length === 1 ? referenceIndices[0] : null;

  const description = `${count} 次构建的趋势图，最新值 ${
    lines[0] ? formatValue(lines[0].values[count - 1], unit) : '—'
  }`;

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
          {rangeStart !== null && (
            <>
              <rect
                className={styles.referenceBand}
                x={xAt(rangeStart)}
                y={MARGIN.top}
                width={Math.max(1, xAt(rangeEnd) - xAt(rangeStart))}
                height={plotHeight}
              />
              <text
                className={styles.markerLabel}
                data-kind="reference"
                x={xAt(rangeStart) + 4}
                y={MARGIN.top - 6}>
                基线区间
              </text>
            </>
          )}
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
                {formatTick(tick)}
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
          {singleReference !== null && (
            <>
              <line
                className={styles.referenceMarker}
                x1={xAt(singleReference)}
                x2={xAt(singleReference)}
                y1={MARGIN.top}
                y2={bottom}
              />
              <text
                className={styles.markerLabel}
                data-kind="reference"
                x={xAt(singleReference) + 4}
                y={MARGIN.top - 6}>
                基线
              </text>
            </>
          )}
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
          {band && (
            <g>
              <path className={styles.band} d={bandPath(band.min, band.max, xAt, yAt)} style={{fill: band.color}} />
              <path className={styles.line} d={linePath(band.mean, xAt, yAt)} style={{stroke: band.color}} />
              {band.mean.map((value, index) =>
                isFiniteNumber(value) ? (
                  <circle
                    key={index}
                    className={styles.point}
                    cx={xAt(index)}
                    cy={yAt(value)}
                    r={index === currentIndex ? 4 : index === active ? 3.5 : 2.5}
                    style={{fill: band.color}}
                  />
                ) : null,
              )}
            </g>
          )}
          {lines.map((line) => (
            <g key={line.id}>
              <path className={styles.line} d={linePath(line.values, xAt, yAt)} style={{stroke: line.color}} />
              {line.values.map((value, index) =>
                isFiniteNumber(value) ? (
                  <circle
                    key={index}
                    className={styles.point}
                    cx={xAt(index)}
                    cy={yAt(value)}
                    r={index === currentIndex ? 4 : index === active ? 3.5 : 2.5}
                    style={{fill: line.color}}
                  />
                ) : null,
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
      {activeBuild && (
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
            {referenceIds.includes(activeBuild.id) && <span className={styles.tag} data-kind="reference">基线</span>}
          </div>
          <div className={styles.tooltipRows}>
            {rows.map((row) => (
              <div className={styles.tooltipRow} key={row.key}>
                <span className={styles.swatch} style={{background: row.color}} />
                <span className={styles.tooltipName}>{row.title}</span>
                <span>{formatValue(row.value, unit)}</span>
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
        {(legendLines ?? lines).map((line) =>
          onToggle ? (
            <button
              key={line.id}
              type="button"
              className={styles.legendButton}
              aria-pressed={!line.hidden}
              title={line.hidden ? '在图表中显示该指标' : '在图表中隐藏该指标'}
              onClick={() => onToggle(line.id)}>
              <span className={styles.swatch} style={{background: line.color}} />
              {line.title}
            </button>
          ) : (
            <span key={line.id} className={styles.legendButton}>
              <span className={styles.swatch} style={{background: line.color}} />
              {line.title}
            </span>
          ),
        )}
        {band && (
          <>
            <span className={styles.legendButton}>
              <span className={styles.swatch} style={{background: band.color}} />
              均值
            </span>
            <span className={styles.legendButton}>
              <span className={styles.swatchBand} style={{background: band.color}} />
              最小–最大
            </span>
          </>
        )}
      </div>
    </div>
  );
}
