import React from 'react';

import styles from './styles.module.css';
import {StatusCounts} from './Status';
import {formatPercent} from '../../lib/benchmark/index.js';

/** Relative change at each ring; the outermost ring is `SPAN`. */
const RINGS = [-0.1, 0, 0.1, 0.2];
const SPAN = 0.2;
const SIZE = {width: 360, height: 300, radius: 92};

function polar(index, count, radius) {
  const angle = -Math.PI / 2 + (index / count) * Math.PI * 2;
  return [
    SIZE.width / 2 + Math.cos(angle) * radius,
    SIZE.height / 2 + Math.sin(angle) * radius,
  ];
}

function radiusFor(change) {
  const clamped = Math.max(-SPAN, Math.min(SPAN, change));
  return ((clamped + SPAN) / (2 * SPAN)) * SIZE.radius;
}

function changeText(entry) {
  return entry.score === null ? '—' : formatPercent(entry.score - 1);
}

function ringLabel(change) {
  const percent = Math.round(change * 100);
  return `${percent > 0 ? '+' : percent < 0 ? '−' : ''}${Math.abs(percent)}%`;
}

/** Ring labels sit between two axes, so they never collide with an axis label. */
function ringAnchor(count, change) {
  const angle = -Math.PI / 2 + Math.PI / count;
  return [
    SIZE.width / 2 + Math.cos(angle) * radiusFor(change),
    SIZE.height / 2 + Math.sin(angle) * radiusFor(change),
  ];
}

/**
 * Radar of the composite change per category: the middle ring is the
 * baseline, so an axis that reaches inside it got worse.
 */
function Radar({entries}) {
  const count = entries.length;
  const centre = SIZE.width / 2;
  const ringPoints = (change) =>
    entries
      .map((_, index) => polar(index, count, radiusFor(change)).join(','))
      .join(' ');

  return (
    <svg
      className={styles.chartSvg}
      viewBox={`0 0 ${SIZE.width} ${SIZE.height}`}
      role="img"
      aria-label={`各维度相对基线的综合变化：${entries
        .map((entry) => `${entry.title} ${changeText(entry)}`)
        .join('，')}`}>
      {RINGS.map((ring) => (
        <polygon key={ring} className={styles.gridLine} fill="none" points={ringPoints(ring)} />
      ))}
      {entries.map((entry, index) => {
        const [x, y] = polar(index, count, SIZE.radius);
        return (
          <line
            key={entry.category}
            className={styles.axisLine}
            x1={centre}
            y1={SIZE.height / 2}
            x2={x}
            y2={y}
          />
        );
      })}
      <polygon
        className={styles.line}
        points={entries
          .map((entry, index) =>
            polar(index, count, radiusFor(entry.score === null ? 0 : entry.score - 1)).join(','),
          )
          .join(' ')}
        style={{fill: 'var(--site-accent)', fillOpacity: 0.16}}
      />
      {entries.map((entry, index) => {
        const [x, y] = polar(index, count, radiusFor(entry.score === null ? 0 : entry.score - 1));
        return (
          <circle
            key={entry.category}
            className={styles.point}
            cx={x}
            cy={y}
            r={3.5}
            style={{fill: 'var(--site-accent)'}}
          />
        );
      })}
      {RINGS.map((ring) => {
        const [x, y] = ringAnchor(count, ring);
        return (
          <text key={ring} className={styles.axisLabel} x={x} y={y + 4} textAnchor="middle">
            {ringLabel(ring)}
          </text>
        );
      })}
      {entries.map((entry, index) => {
        const [x, y] = polar(index, count, SIZE.radius + 16);
        const anchor = x < centre - 1 ? 'end' : x > centre + 1 ? 'start' : 'middle';
        return (
          <text key={entry.category} className={styles.axisLabel} x={x} y={y} textAnchor={anchor}>
            {entry.title}
            <tspan x={x} dy="1.3em">
              {changeText(entry)}
            </tspan>
          </text>
        );
      })}
    </svg>
  );
}

function DimensionTile({entry}) {
  return (
    <div className={styles.dimension} data-status={entry.status}>
      <span className={styles.dimensionTitle}>{entry.title}</span>
      <span className={`${styles.score} ${styles.dimensionValue}`}>{changeText(entry)}</span>
      <span className={styles.dimensionNote}>
        {entry.metrics} 项指标 · {entry.cases} 个用例 · {entry.sources.length} 个来源
      </span>
      <StatusCounts counts={entry.counts} />
    </div>
  );
}

/** How every performance dimension is doing, as a radar plus one tile each. */
export default function DimensionBoard({categories}) {
  const scored = categories.filter((entry) => entry.score !== null);
  return (
    <div className={styles.dimensionCard}>
      {scored.length >= 3 && <Radar entries={scored} />}
      <div className={styles.dimensionGrid}>
        {categories.map((entry) => (
          <DimensionTile key={entry.category} entry={entry} />
        ))}
      </div>
    </div>
  );
}
