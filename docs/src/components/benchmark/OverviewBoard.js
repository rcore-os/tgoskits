import React, {useMemo} from 'react';

import styles from './styles.module.css';
import DimensionBoard from './DimensionBoard';
import Sparkline from './Sparkline';
import {StatusCounts} from './Status';
import {
  categoryTitle,
  formatPercent,
  summarizeCategories,
  summarizeSources,
} from '../../lib/benchmark/index.js';

const COMMIT_BASE = 'https://github.com/rcore-os/tgoskits/commit/';
const RUN_BASE = 'https://github.com/rcore-os/tgoskits/actions/runs/';

/**
 * One source: its latest build, the composite change and the status counts.
 * The whole card opens the source; the title carries the click target, so the
 * links inside the card stay clickable on their own.
 */
function SourceCard({entry, onOpen}) {
  const {currentBuild, summary} = entry;
  return (
    <div className={`${styles.stat} ${styles.sourceCard}`} data-status={summary.status}>
      <button
        type="button"
        className={`${styles.statLabel} ${styles.sourceCardLink}`}
        title={`查看 ${entry.title} 明细`}
        onClick={() => onOpen(entry.id)}>
        {entry.title}
      </button>
      <span className={`${styles.score} ${styles.boardScore}`}>
        {summary.score === null ? '—' : formatPercent(summary.score - 1)}
      </span>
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
 * Cross-source overview: what the page shows before a source is chosen. One
 * card per source and one row per case, grouped by source.
 */
export default function OverviewBoard({sources, onOpenSource, onOpenCase}) {
  const board = useMemo(() => summarizeSources(sources), [sources]);
  const categories = useMemo(() => summarizeCategories(sources), [sources]);

  return (
    <section className={`${styles.container} ${styles.board}`} aria-label="性能总览">
      <div className={styles.boardHead}>
        <h2 className={styles.boardTitle}>性能总览</h2>
        <p className={styles.boardLead}>
          各数据源最近一次构建相对基线的整体变化，以及每个用例的状态与近期趋势。点击用例查看逐项数据，或在上方数据源里选择 AxVisor、StarryOS。
        </p>
      </div>

      <div className={styles.statGrid}>
        {board.sources.map((entry) => (
          <SourceCard key={entry.id} entry={entry} onOpen={onOpenSource} />
        ))}
      </div>

      <div className={styles.boardTable}>
        <h3 className={styles.tableTitle}>维度总览</h3>
        <DimensionBoard categories={categories} />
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
