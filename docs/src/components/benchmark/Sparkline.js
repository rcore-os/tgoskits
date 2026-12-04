import React from 'react';

import styles from './styles.module.css';
import {isFiniteNumber, linePath} from '../../lib/benchmark/geometry.js';

/** Compact trend line for a table row; needs at least two measured builds. */
export default function Sparkline({
  values,
  color = 'var(--bench-series-1)',
  width = 104,
  height = 26,
}) {
  const points = values
    .map((value, index) => ({index, value}))
    .filter((point) => isFiniteNumber(point.value));
  if (points.length < 2) return <span className={styles.sparkEmpty}>—</span>;

  const low = Math.min(...points.map((point) => point.value));
  const high = Math.max(...points.map((point) => point.value));
  const span = high - low;
  const xAt = (index) => 3 + (index / (values.length - 1)) * (width - 6);
  const yAt = (value) =>
    span === 0 ? height / 2 : 3 + (1 - (value - low) / span) * (height - 6);
  const last = points[points.length - 1];

  return (
    <svg
      className={styles.spark}
      width={width}
      height={height}
      viewBox={`0 0 ${width} ${height}`}
      aria-hidden="true">
      <path className={styles.line} d={linePath(values, xAt, yAt)} style={{stroke: color}} />
      <circle
        className={styles.point}
        cx={xAt(last.index)}
        cy={yAt(last.value)}
        r={2.5}
        style={{fill: color}}
      />
    </svg>
  );
}
