import React from 'react';

import styles from './styles.module.css';

const WINDOW_LABELS = {10: '最近 10 次构建', 30: '最近 30 次构建', 0: '全部构建'};

/** Current build, trend range and view of the selected source. */
function DetailFields({view, onChange}) {
  const {source, currentBuild} = view;
  const builds = [...source.builds].reverse();

  return (
    <>
      <label className={styles.field}>
        <span className={styles.fieldLabel}>当前构建</span>
        <select
          className={styles.select}
          value={currentBuild.id}
          onChange={(event) => onChange({build: event.target.value})}>
          {builds.map((build) => (
            <option key={build.id} value={build.id}>
              #{build.index} · {build.date} · {build.shortRevision}（{build.metricCount} 项）
            </option>
          ))}
        </select>
      </label>

      <label className={styles.field}>
        <span className={styles.fieldLabel}>趋势范围</span>
        <select
          className={styles.select}
          value={view.windowSize}
          onChange={(event) => onChange({window: event.target.value})}>
          {Object.entries(WINDOW_LABELS).map(([value, label]) => (
            <option key={value} value={value}>
              {label}
            </option>
          ))}
        </select>
      </label>

      <div className={styles.field}>
        <span className={styles.fieldLabel}>视图</span>
        <div className={styles.segmented} role="group" aria-label="视图">
          <button
            type="button"
            className={styles.segment}
            aria-pressed={view.view === 'charts'}
            onClick={() => onChange({view: 'charts'})}>
            图表
          </button>
          <button
            type="button"
            className={styles.segment}
            aria-pressed={view.view === 'table'}
            onClick={() => onChange({view: 'table'})}>
            表格
          </button>
        </div>
      </div>
    </>
  );
}

/**
 * Sticky bar with the fields of the selected source: current build, trend
 * range and view. The data source lives in the left navigation, so the
 * overview, which is cross-source, has no bar at all.
 */
export default function ControlBar({view, onChange}) {
  return (
    <div className={styles.controls}>
      <div className={`${styles.container} ${styles.controlsInner}`}>
        <DetailFields view={view} onChange={onChange} />
      </div>
    </div>
  );
}
