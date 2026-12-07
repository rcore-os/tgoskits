import React from 'react';

import styles from './styles.module.css';
import {
  STATUS_FILTERS,
  categoryTitle,
  referenceThresholdText,
} from '../../lib/benchmark/index.js';

const STATUS_FILTER_LABELS = {
  all: '全部状态',
  changed: '有变化',
  regressed: '退化',
  watch: '关注',
  improved: '改善',
  stable: '持平',
  new: '新增',
  absent: '缺失',
};

const LEGEND = ['regressed', 'watch', 'improved', 'stable'];

/**
 * Case, environment and metric filters for the current source. The case and
 * environment chips select one value each; pressing the selected chip again
 * clears it.
 */
export default function FilterBar({
  caseOptions,
  selectedCase,
  onCase,
  environmentOptions,
  selectedEnv,
  onEnv,
  status,
  onStatus,
  query,
  onQuery,
  retired,
  onRetired,
  onReset,
  canReset,
  onExport,
  exportCount,
}) {
  const categories = new Map();
  for (const option of caseOptions) {
    if (!categories.has(option.category)) categories.set(option.category, []);
    categories.get(option.category).push(option);
  }

  return (
    <section className={`${styles.container} ${styles.filters}`} aria-label="筛选">
      <div className={styles.filterRow} role="group" aria-label="用例">
        <span className={styles.filterLabel}>用例</span>
        <button
          type="button"
          className={styles.filterChip}
          aria-pressed={selectedCase === ''}
          onClick={() => onCase('')}>
          全部
        </button>
        {[...categories].map(([category, options]) => (
          <span className={styles.filterGroup} key={category}>
            <span className={styles.filterGroupName}>{categoryTitle(category)}</span>
            {options.map((option) => (
              <button
                key={option.id}
                type="button"
                className={styles.filterChip}
                aria-pressed={selectedCase === option.id}
                onClick={() => onCase(selectedCase === option.id ? '' : option.id)}
                title={option.present ? undefined : '当前构建没有测量该用例'}>
                <span className={styles.dot} data-status={option.status} />
                {option.title}
              </button>
            ))}
          </span>
        ))}
      </div>

      <div className={styles.filterRow} role="group" aria-label="运行环境">
        <span className={styles.filterLabel}>运行环境</span>
        <button
          type="button"
          className={styles.filterChip}
          aria-pressed={selectedEnv === ''}
          onClick={() => onEnv('')}>
          全部
        </button>
        {environmentOptions.map((environment) => (
          <button
            key={environment.id}
            type="button"
            className={styles.filterChip}
            aria-pressed={selectedEnv === environment.id}
            onClick={() => onEnv(selectedEnv === environment.id ? '' : environment.id)}>
            {environment.label}
          </button>
        ))}
      </div>

      <div className={styles.filterRow}>
        <span className={styles.filterLabel}>指标</span>
        <select
          className={styles.select}
          value={status}
          aria-label="指标状态"
          onChange={(event) => onStatus(event.target.value)}>
          {STATUS_FILTERS.map((value) => (
            <option key={value} value={value}>
              {STATUS_FILTER_LABELS[value]}
            </option>
          ))}
        </select>
        <span className={styles.searchBox}>
          <input
            className={styles.input}
            type="search"
            value={query}
            aria-label="搜索指标"
            placeholder="搜索指标、分组或用例"
            onChange={(event) => onQuery(event.target.value)}
          />
        </span>
        <label className={styles.checkbox}>
          <input
            type="checkbox"
            checked={retired}
            onChange={(event) => onRetired(event.target.checked)}
          />
          包含当前构建未测量的历史指标
        </label>
        <button type="button" className={styles.button} onClick={onReset} disabled={!canReset}>
          重置筛选
        </button>
        <button type="button" className={styles.button} onClick={onExport} disabled={exportCount === 0}>
          导出 CSV（{exportCount}）
        </button>
      </div>

      <div className={styles.legend}>
        {LEGEND.map((item) => (
          <span className={styles.legendItem} data-status={item} key={item}>
            <span className={styles.legendSwatch} />
            {STATUS_FILTER_LABELS[item]}
          </span>
        ))}
        <span>{referenceThresholdText()}；基线区间是参考构建的最小值到最大值。</span>
      </div>
    </section>
  );
}
