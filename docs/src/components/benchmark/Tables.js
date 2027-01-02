import React from 'react';

import styles from './styles.module.css';
import Sparkline from './Sparkline';
import {StatusBadge} from './Status';
import {SERIES_COLORS} from './TrendChart';
import {formatPercent, formatUnit, formatValue} from '../../lib/benchmark/index.js';

const COMMIT_BASE = 'https://github.com/rcore-os/tgoskits/commit/';

/** Current value, baseline, change and trend for every visible series. */
export function ComparisonTable({
  groups,
  windowBuilds,
  windowStart,
  currentIndex,
  hidden,
}) {
  const hasLinux = groups.some(({items}) =>
    items.some((item) => !hidden.has(item.seriesId) && item.series.linux),
  );
  const body = [];
  for (const {group, items} of groups) {
    const visible = items.filter((item) => !hidden.has(item.seriesId));
    if (visible.length === 0) continue;
    body.push(
      <tr className={styles.groupRow} key={group.id}>
        <th colSpan={hasLinux ? 7 : 6} title={group.path}>
          {group.title}
          {group.details.map((detail) => (
            <code key={detail}>{detail}</code>
          ))}
          <span className={styles.muted}> · {formatUnit(group.unit)}</span>
        </th>
      </tr>,
    );
    visible.forEach((item, index) => {
      body.push(
        <ComparisonRow
          key={item.seriesId}
          item={item}
          unit={group.unit}
          color={SERIES_COLORS[index % SERIES_COLORS.length]}
          values={item.series.values.slice(windowStart, windowStart + windowBuilds.length)}
          currentIndex={currentIndex}
          showLinux={hasLinux}
        />,
      );
    });
  }
  if (body.length === 0) return null;

  return (
    <div className={styles.tableWrap}>
      <table className={styles.table}>
        <thead>
          <tr>
            <th>指标</th>
            <th className={styles.num}>当前值</th>
            {hasLinux && (
              <th
                className={`${styles.num} ${styles.linuxValue}`}
                title="同一构建的 Linux 实测对照；历史缺失显示 —">
                Linux（同轮）
              </th>
            )}
            <th className={styles.num}>基线</th>
            <th className={styles.num}>变化</th>
            <th>状态</th>
            <th>趋势</th>
          </tr>
        </thead>
        <tbody>{body}</tbody>
      </table>
    </div>
  );
}

function ComparisonRow({item, unit, color, values, currentIndex, showLinux}) {
  const {series} = item;
  const linuxValue = series.linux?.values[currentIndex] ?? null;
  return (
    <tr>
      <td title={series.id}>
        {series.title}
        {series.title !== series.label && <span className={styles.mono}> {series.label}</span>}
      </td>
      <td className={styles.num}>{formatValue(item.current, unit)}</td>
      {showLinux && (
        <td
          className={`${styles.num} ${styles.linuxValue}`}
          title={series.linux?.id ?? '同轮无 Linux 对照'}>
          {formatValue(linuxValue, unit)}
        </td>
      )}
      <td className={styles.num}>{formatValue(item.baseline, unit)}</td>
      <td className={styles.num}>{item.delta === null ? '—' : formatPercent(item.delta)}</td>
      <td>
        <StatusBadge status={item.status} />
      </td>
      <td>
        <Sparkline values={values} color={color} />
      </td>
    </tr>
  );
}

/** Every build in the window as a row, with any paired Linux columns next to their series. */
export function TrendTable({
  group,
  items,
  windowBuilds,
  windowStart,
  currentId,
  hidden,
}) {
  const visible = items.filter((item) => !hidden.has(item.seriesId));
  if (visible.length === 0) return null;

  const rows = [];
  for (let position = windowBuilds.length - 1; position >= 0; position -= 1) {
    const build = windowBuilds[position];
    const index = windowStart + position;
    const rowClass = build.id === currentId ? styles.rowCurrent : undefined;
    rows.push(
      <tr className={rowClass} key={build.id}>
        <th scope="row">#{build.index}</th>
        <td>{build.date}</td>
        <td>
          <a href={`${COMMIT_BASE}${build.revision}`} target="_blank" rel="noreferrer">
            {build.shortRevision}
          </a>
        </td>
        {visible.map((item) => (
          <React.Fragment key={item.seriesId}>
            <td className={styles.num}>
              {formatValue(item.series.values[index], group.unit)}
            </td>
            {item.series.linux && (
              <td className={`${styles.num} ${styles.linuxValue}`}>
                {formatValue(item.series.linux.values[index], group.unit)}
              </td>
            )}
          </React.Fragment>
        ))}
      </tr>,
    );
  }

  return (
    <div className={styles.tableWrap}>
      <table className={styles.table}>
        <thead>
          <tr>
            <th>构建</th>
            <th>日期</th>
            <th>修订</th>
            {visible.map((item) => (
              <React.Fragment key={item.seriesId}>
                <th className={styles.num}>{item.series.title}</th>
                {item.series.linux && (
                  <th
                    className={`${styles.num} ${styles.linuxValue}`}
                    title={item.series.linux.id}>
                    {item.series.title} · Linux（同轮）
                  </th>
                )}
              </React.Fragment>
            ))}
          </tr>
        </thead>
        <tbody>{rows}</tbody>
      </table>
    </div>
  );
}
