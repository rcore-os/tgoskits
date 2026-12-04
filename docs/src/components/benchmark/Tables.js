import React from 'react';

import styles from './styles.module.css';
import Sparkline from './Sparkline';
import {StatusBadge} from './Status';
import {SERIES_COLORS} from './TrendChart';
import {formatPercent, formatUnit, formatValue} from '../../lib/benchmark/index.js';

const COMMIT_BASE = 'https://github.com/rcore-os/tgoskits/commit/';

/** Current value, baseline, change and trend for every visible series. */
export function ComparisonTable({groups, windowBuilds, windowStart, hidden}) {
  const body = [];
  for (const {group, items} of groups) {
    const visible = items.filter((item) => !hidden.has(item.seriesId));
    if (visible.length === 0) continue;
    body.push(
      <tr className={styles.groupRow} key={group.id}>
        <th colSpan={6} title={group.path}>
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

function ComparisonRow({item, unit, color, values}) {
  const {series, reference} = item;
  return (
    <tr>
      <td title={series.id}>
        {series.title}
        {series.title !== series.label && <span className={styles.mono}> {series.label}</span>}
      </td>
      <td className={styles.num}>{formatValue(item.current, unit)}</td>
      <td className={styles.num}>
        {formatValue(item.baseline, unit)}
        {reference.count > 1 && (
          <span className={styles.muted}>
            （{formatValue(reference.min, unit)}–{formatValue(reference.max, unit)}）
          </span>
        )}
      </td>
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

/** Every build in the window as a row, one column per visible series. */
export function TrendTable({
  group,
  items,
  windowBuilds,
  windowStart,
  currentId,
  referenceIds,
  hidden,
}) {
  const visible = items.filter((item) => !hidden.has(item.seriesId));
  if (visible.length === 0) return null;

  const rows = [];
  for (let position = windowBuilds.length - 1; position >= 0; position -= 1) {
    const build = windowBuilds[position];
    const index = windowStart + position;
    const rowClass =
      build.id === currentId
        ? styles.rowCurrent
        : referenceIds.includes(build.id)
          ? styles.rowReference
          : undefined;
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
          <td className={styles.num} key={item.seriesId}>
            {formatValue(item.series.values[index], group.unit)}
          </td>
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
              <th className={styles.num} key={item.seriesId}>
                {item.series.title}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>{rows}</tbody>
      </table>
    </div>
  );
}
