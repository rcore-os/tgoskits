import React from 'react';

import styles from './styles.module.css';
import {THRESHOLDS, buildLabel} from '../../lib/benchmark/index.js';

const WINDOW_LABELS = {10: '最近 10 次构建', 30: '最近 30 次构建', 0: '全部构建'};

/** Current build, baseline, trend range and view of the selected source. */
function DetailFields({view, onChange}) {
  const {source, currentBuild, baseMode, baseIndex, currentIndex} = view;
  const builds = [...source.builds].reverse();
  const autoCount = Math.min(THRESHOLDS.referenceBuilds, currentIndex);
  const baseValue = baseMode === 'build' ? source.builds[baseIndex].id : baseMode;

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
        <span className={styles.fieldLabel}>基线</span>
        <select
          className={styles.select}
          value={baseValue}
          onChange={(event) => onChange({base: event.target.value})}>
          <option value="auto">
            {autoCount > 0 ? `最近 ${autoCount} 次构建的中位数` : '最近几次构建的中位数（暂无）'}
          </option>
          <option value="prev" disabled={currentIndex === 0}>
            上一次构建
          </option>
          <optgroup label="指定构建">
            {builds
              .filter((build) => build.id !== currentBuild.id)
              .map((build) => (
                <option key={build.id} value={build.id}>
                  {buildLabel(build)}
                </option>
              ))}
          </optgroup>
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
 * Sticky bar: the data source, then the fields of the selected source. The
 * overview is cross-source, so it only offers the source choice.
 */
export default function ControlBar({sources, view, overview, onSource, onChange}) {
  return (
    <div className={styles.controls}>
      <div className={`${styles.container} ${styles.controlsInner}`}>
        <div className={styles.field}>
          <span className={styles.fieldLabel}>数据源</span>
          <div className={styles.segmented} role="group" aria-label="数据源">
            <button
              type="button"
              className={styles.segment}
              aria-pressed={overview}
              onClick={() => onSource('')}>
              总览
            </button>
            {sources.map((item) => (
              <button
                key={item.id}
                type="button"
                className={styles.segment}
                aria-pressed={!overview && view?.source.id === item.id}
                onClick={() => onSource(item.id)}>
                {item.title}
                <small>{item.builds.length}</small>
              </button>
            ))}
          </div>
        </div>

        {!overview && view && <DetailFields view={view} onChange={onChange} />}
      </div>
    </div>
  );
}
