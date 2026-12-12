import React, {useMemo} from 'react';

import styles from './styles.module.css';
import Sparkline from './Sparkline';
import {OriginTag, StatusCounts} from './Status';
import {
  CATEGORIES,
  caseCategory,
  categoryTitle,
  compareSeries,
  formatPercent,
  summarizeComparisons,
  summarizeSources,
} from '../../lib/benchmark/index.js';

const COMMIT_BASE = 'https://github.com/rcore-os/tgoskits/commit/';
const RUN_BASE = 'https://github.com/rcore-os/tgoskits/actions/runs/';

/** Statuses in the order the ring and the composition bar draw them. */
const STATUS_ORDER = ['regressed', 'watch', 'improved', 'stable', 'absent', 'new', 'neutral'];

const total = (counts) => STATUS_ORDER.reduce((sum, status) => sum + (counts[status] ?? 0), 0);

/** Ring of the status shares; every segment is coloured by its own status. */
function Donut({counts, size = 132, thickness = 20}) {
  const sum = total(counts);
  const radius = (size - thickness) / 2;
  const circumference = 2 * Math.PI * radius;
  let offset = 0;
  const segments = STATUS_ORDER.filter((status) => (counts[status] ?? 0) > 0).map((status) => {
    const dash = (counts[status] / sum) * circumference;
    const segment = (
      <circle
        key={status}
        data-status={status}
        cx={size / 2}
        cy={size / 2}
        r={radius}
        fill="none"
        strokeWidth={thickness}
        strokeDasharray={`${dash.toFixed(2)} ${(circumference - dash).toFixed(2)}`}
        strokeDashoffset={(-offset).toFixed(2)}
        transform={`rotate(-90 ${size / 2} ${size / 2})`}
      />
    );
    offset += dash;
    return segment;
  });
  return (
    <svg
      className={styles.donut}
      width={size}
      height={size}
      viewBox={`0 0 ${size} ${size}`}
      role="img"
      aria-label={`状态构成：${STATUS_ORDER.filter((status) => (counts[status] ?? 0) > 0)
        .map((status) => `${status} ${counts[status]}`)
        .join('，')}`}>
      {/* The track keeps the lightest segment readable against the card. */}
      <circle
        className={styles.donutTrack}
        cx={size / 2}
        cy={size / 2}
        r={radius}
        fill="none"
        strokeWidth={thickness}
      />
      {sum === 0 ? null : segments}
    </svg>
  );
}

/** One bar of status shares, for a category row. */
function Composition({counts}) {
  return (
    <div className={styles.composition} role="img" aria-label={`状态构成：${total(counts)} 项`}>
      {STATUS_ORDER.filter((status) => (counts[status] ?? 0) > 0).map((status) => (
        <span
          key={status}
          className={styles.compositionPart}
          data-status={status}
          style={{flexGrow: counts[status]}}
          title={`${status} ${counts[status]}`}
        />
      ))}
    </div>
  );
}

/** One source: the ring of its statuses, the counts and the composite change. */
function SourceCard({entry, onOpen}) {
  const {currentBuild, summary} = entry;
  return (
    <div className={styles.donutCard} data-status={summary.status}>
      <Donut counts={summary.counts} />
      <div className={styles.donutBody}>
        <button
          type="button"
          className={styles.donutTitle}
          title={`查看 ${entry.title} 明细`}
          onClick={() => onOpen(entry.id)}>
          {entry.title}
        </button>
        <span className={styles.statNote}>
          #{currentBuild.index} · {currentBuild.date} ·{' '}
          <a href={`${COMMIT_BASE}${currentBuild.revision}`} target="_blank" rel="noreferrer">
            {currentBuild.shortRevision}
          </a>
          {currentBuild.runId && (
            <>
              {' '}
              ·{' '}
              <a href={`${RUN_BASE}${currentBuild.runId}`} target="_blank" rel="noreferrer">
                运行记录
              </a>
            </>
          )}
          {' · '}
          {entry.builds} 次构建
        </span>
        <StatusCounts counts={summary.counts} />
      </div>
      <div className={styles.donutScore}>
        <span className={`${styles.score} ${styles.boardScore}`}>
          {summary.score === null ? '—' : formatPercent(summary.score - 1)}
        </span>
        <span className={styles.statNote}>综合变化</span>
      </div>
    </div>
  );
}

/** One case of one source: how many metrics it has and how they are doing. */
function CaseRow({row, onOpen}) {
  return (
    <tr data-status={row.status}>
      <td>{row.sourceTitle}</td>
      <td>
        <button type="button" className={styles.linkButton} onClick={() => onOpen(row)}>
          {row.title}
        </button>
        {row.title !== row.caseId && (
          <span className={`${styles.caseId} ${styles.boardCaseId}`}>{row.caseId}</span>
        )}
        <OriginTag caseId={row.caseId} />
      </td>
      <td>
        <span className={styles.caseCategory}>{categoryTitle(row.category)}</span>
      </td>
      <td className={styles.num}>{row.metrics}</td>
      <td className={styles.num}>
        <span className={styles.score}>
          {row.score === null ? '—' : formatPercent(row.score - 1)}
        </span>
      </td>
      <td>
        <StatusCounts counts={row.counts} />
      </td>
      <td>
        <Sparkline values={row.trend} color="var(--status-color, var(--bench-series-1))" />
      </td>
    </tr>
  );
}

/**
 * Cross-source overview: one ring per source, the composition of every
 * category, then every case. The rings answer "how is this system doing", the
 * bars "which category", the table "which case".
 */
export default function OverviewBoard({sources, onOpenSource, onOpenCase}) {
  const board = useMemo(() => summarizeSources(sources), [sources]);

  // One row per source and category, from the same comparisons the page uses.
  const categoryRows = useMemo(() => {
    const known = Object.keys(CATEGORIES);
    return sources.flatMap((source) => {
      const lastIndex = source.builds.length - 1;
      const buckets = new Map();
      for (const series of source.series) {
        const category = caseCategory(series.caseId);
        if (!buckets.has(category)) buckets.set(category, []);
        buckets.get(category).push(compareSeries(series, lastIndex));
      }
      return [...buckets.entries()]
        .sort((left, right) => known.indexOf(left[0]) - known.indexOf(right[0]))
        .map(([category, items]) => {
          const summary = summarizeComparisons(items);
          return {
            sourceId: source.id,
            sourceTitle: source.title,
            category,
            title: categoryTitle(category),
            metrics: items.length,
            counts: summary.counts,
            score: summary.score,
          };
        });
    });
  }, [sources]);

  return (
    <section className={`${styles.container} ${styles.board}`} aria-label="性能总览">
      <div className={styles.boardHead}>
        <h2 className={styles.boardTitle}>性能总览</h2>
        <p className={styles.boardLead}>
          每个数据源最近一次构建相对基线的状态构成与综合变化，下面是各分类的构成和全部用例。点击数据源或用例查看逐项数据。
        </p>
      </div>

      <div className={styles.donutGrid}>
        {board.sources.map((entry) => (
          <SourceCard key={entry.id} entry={entry} onOpen={onOpenSource} />
        ))}
      </div>

      <div className={styles.boardTable}>
        <h3 className={styles.tableTitle}>各分类构成</h3>
        <div className={styles.tableWrap}>
          <table className={styles.table}>
            <thead>
              <tr>
                <th>数据源</th>
                <th>分类</th>
                <th className={styles.num}>指标</th>
                <th>构成</th>
                <th>状态</th>
                <th className={styles.num}>综合变化</th>
              </tr>
            </thead>
            <tbody>
              {categoryRows.map((row) => (
                <tr key={`${row.sourceId}/${row.category}`}>
                  <td>{row.sourceTitle}</td>
                  <td>{row.title}</td>
                  <td className={styles.num}>{row.metrics}</td>
                  <td className={styles.compositionCell}>
                    <Composition counts={row.counts} />
                  </td>
                  <td>
                    <StatusCounts counts={row.counts} />
                  </td>
                  <td className={styles.num}>
                    <span className={styles.score}>
                      {row.score === null ? '—' : formatPercent(row.score - 1)}
                    </span>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>

      <div className={styles.boardTable}>
        <h3 className={styles.tableTitle}>全部用例（{board.cases.length}）</h3>
        <div className={styles.tableWrap}>
          <table className={styles.table}>
            <thead>
              <tr>
                <th>数据源</th>
                <th>用例</th>
                <th>分类</th>
                <th className={styles.num}>指标</th>
                <th className={styles.num}>综合变化</th>
                <th>状态</th>
                <th>趋势</th>
              </tr>
            </thead>
            <tbody>
              {board.cases.map((row) => (
                <CaseRow key={`${row.sourceId}/${row.caseId}`} row={row} onOpen={onOpenCase} />
              ))}
            </tbody>
          </table>
        </div>
      </div>
    </section>
  );
}
