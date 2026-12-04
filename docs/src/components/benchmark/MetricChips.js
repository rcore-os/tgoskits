import React from 'react';

import styles from './styles.module.css';
import {STATUS_LABELS} from './Status';
import {formatPercent, formatValue} from '../../lib/benchmark/index.js';

/**
 * One row of metric chips per chart group, like the reference dashboard:
 * the checkbox decides whether the series is drawn and tabulated.
 */
export default function MetricChips({groups, hidden, onToggle}) {
  return (
    <div className={styles.chips}>
      {groups.map(({group, items}) => (
        <div className={styles.chipRow} key={group.id}>
          <span className={styles.chipGroup}>
            <span className={styles.chipGroupTitle}>{group.title}</span>
            {group.details.map((detail) => (
              <code className={styles.chipGroupDetail} key={detail}>
                {detail}
              </code>
            ))}
          </span>
          <div className={styles.chipList}>
            {items.map((item) => (
              <label className={styles.chip} data-status={item.status} key={item.seriesId}>
                <input
                  type="checkbox"
                  checked={!hidden.has(item.seriesId)}
                  onChange={() => onToggle(item.seriesId)}
                />
                <span className={styles.chipName}>{item.series.title}</span>
                <span className={styles.chipValue}>{formatValue(item.current, group.unit)}</span>
                <span className={styles.chipDelta}>
                  {item.delta === null ? STATUS_LABELS[item.status] : formatPercent(item.delta)}
                </span>
              </label>
            ))}
          </div>
        </div>
      ))}
    </div>
  );
}
