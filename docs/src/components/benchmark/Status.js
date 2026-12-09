import React from 'react';

import styles from './styles.module.css';
import {ORIGIN_LABELS, caseOrigin, formatPercent} from '../../lib/benchmark/index.js';

export const STATUS_LABELS = {
  regressed: '退化',
  watch: '关注',
  improved: '改善',
  stable: '持平',
  new: '新增',
  absent: '缺失',
  neutral: '无方向',
};

const COUNT_ORDER = ['regressed', 'watch', 'improved', 'stable', 'new', 'absent'];

export function StatusBadge({status}) {
  return (
    <span className={styles.badge} data-status={status}>
      {STATUS_LABELS[status] ?? status}
    </span>
  );
}

/** Signed change against the baseline, with an arrow for the raw direction. */
export function Delta({comparison}) {
  if (comparison.delta === null) {
    return (
      <span className={styles.score} data-status={comparison.status}>
        {STATUS_LABELS[comparison.status] ?? '—'}
      </span>
    );
  }
  const arrow = comparison.delta > 0 ? '↑' : comparison.delta < 0 ? '↓' : '';
  return (
    <span className={styles.score} data-status={comparison.status}>
      {arrow} {formatPercent(comparison.delta)}
    </span>
  );
}

export function StatusCounts({counts}) {
  const present = COUNT_ORDER.filter((status) => counts[status] > 0);
  if (present.length === 0) return null;
  return (
    <span className={styles.statCounts}>
      {present.map((status) => (
        <span key={status} className={styles.badge} data-status={status}>
          {STATUS_LABELS[status]} {counts[status]}
        </span>
      ))}
    </span>
  );
}

/** 通用 suite or a measurement of our own, next to a case title. */
export function OriginTag({caseId}) {
  const origin = caseOrigin(caseId);
  if (!origin) return null;
  return (
    <span className={styles.originTag} data-origin={origin}>
      {ORIGIN_LABELS[origin] ?? origin}
    </span>
  );
}

/** One-line summary of a set of comparisons: counts plus the composite index. */
export function SummaryLine({summary}) {
  if (summary.comparable === 0) return null;
  return (
    <span className={styles.caseSummary}>
      <span className={styles.score} data-status={summary.status}>
        较基线 {formatPercent(summary.score - 1)}
      </span>
      <StatusCounts counts={summary.counts} />
    </span>
  );
}
