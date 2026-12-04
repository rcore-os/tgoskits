import React, {useState} from 'react';

import styles from './styles.module.css';
import {StatusCounts} from './Status';
import {
  baselineLabel,
  formatPercent,
  formatValue,
  referenceThresholdText,
} from '../../lib/benchmark/index.js';

const COMMIT_BASE = 'https://github.com/rcore-os/tgoskits/commit/';
const RUN_BASE = 'https://github.com/rcore-os/tgoskits/actions/runs/';
const REGRESSION_LIMIT = 8;

function Stat({label, value, note}) {
  return (
    <div className={styles.stat}>
      <span className={styles.statLabel}>{label}</span>
      <span className={styles.statValue}>{value}</span>
      {note && <span className={styles.statNote}>{note}</span>}
    </div>
  );
}

/** Build facts, the composite change and the regressions of the current view. */
export default function Overview({view, summary, regressions, onJump}) {
  const [expanded, setExpanded] = useState(false);
  const {source, currentBuild} = view;
  const first = source.builds[0];
  const last = source.builds[source.builds.length - 1];
  const shown = expanded ? regressions : regressions.slice(0, REGRESSION_LIMIT);

  return (
    <section className={`${styles.container} ${styles.overview}`} aria-label="概览">
      <div className={styles.statGrid}>
        <Stat
          label="构建"
          value={source.builds.length}
          note={`${first.date} → ${last.date}`}
        />
        <Stat
          label="当前构建"
          value={`#${currentBuild.index}`}
          note={
            <>
              {currentBuild.date} ·{' '}
              <a
                href={`${COMMIT_BASE}${currentBuild.revision}`}
                target="_blank"
                rel="noreferrer">
                {currentBuild.shortRevision}
              </a>{' '}
              · {currentBuild.metricCount} 项指标
              {currentBuild.runId && (
                <>
                  {' '}
                  ·{' '}
                  <a href={`${RUN_BASE}${currentBuild.runId}`} target="_blank" rel="noreferrer">
                    运行记录
                  </a>
                </>
              )}
            </>
          }
        />
        <Stat
          label="基线"
          value={<span className={styles.statText}>{baselineLabel(view)}</span>}
          note={referenceThresholdText()}
        />
        <Stat
          label="综合变化"
          value={summary.score === null ? '—' : formatPercent(summary.score - 1)}
          note={
            summary.comparable > 0
              ? `${summary.comparable} 项可比指标的几何平均，已按指标方向归一化`
              : '当前构建没有可与基线比较的指标'
          }
        />
        <Stat
          label="指标状态"
          value={<StatusCounts counts={summary.counts} />}
          note="相对基线区间的判定结果"
        />
      </div>

      {regressions.length > 0 && (
        <div className={styles.alert}>
          <div className={styles.alertHead}>
            <h3 className={styles.alertTitle}>相对基线退化的指标（{regressions.length}）</h3>
            <span className={styles.alertHint}>按劣化幅度排序 · 点击指标跳到对应图表</span>
          </div>
          <ul className={styles.alertList}>
            {shown.map((item) => (
              <li className={styles.alertItem} key={item.seriesId}>
                <button
                  type="button"
                  className={styles.alertMetric}
                  onClick={() => onJump(item)}>
                  {item.series.id}
                </button>
                <span className={styles.alertValues}>
                  {formatValue(item.baseline, item.series.unit)} -&gt;{' '}
                  {formatValue(item.current, item.series.unit)} {item.series.unit}（
                  {formatPercent(item.delta)}）{item.delta > 0 ? '↑' : '↓'}
                </span>
              </li>
            ))}
          </ul>
          {regressions.length > REGRESSION_LIMIT && (
            <button type="button" className={styles.linkButton} onClick={() => setExpanded(!expanded)}>
              {expanded ? '收起' : `展开全部 ${regressions.length} 项`}
            </button>
          )}
        </div>
      )}
    </section>
  );
}
