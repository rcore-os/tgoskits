import React, {useMemo, useState} from 'react';

import styles from './styles.module.css';
import Sparkline from './Sparkline';
import {StatusBadge, StatusCounts} from './Status';
import {
  ALERT_RANGES,
  alertDates,
  alertHistory,
  collectAlerts,
  formatPercent,
  formatValue,
  groupAlertsByDate,
  latestAlertDate,
  summarizeAlerts,
} from '../../lib/benchmark/index.js';

const COMMIT_BASE = 'https://github.com/rcore-os/tgoskits/commit/';

const RANGE_LABELS = {
  latest: '最新一次构建',
  '7d': '近 7 天',
  '30d': '近 30 天',
  all: '全部历史',
};

/** Signed change with an arrow for the raw direction of the metric. */
function Change({item}) {
  const arrow = item.delta > 0 ? '↑' : item.delta < 0 ? '↓' : '';
  return (
    <span className={styles.score} data-status={item.status}>
      {arrow} {formatPercent(item.delta)}
    </span>
  );
}

/**
 * The last ten builds of one alert, each with its own baseline, plus the
 * sparkline of the same values and the button that opens the chart.
 */
function AlertDetail({item, onOpenChart}) {
  const rows = useMemo(() => alertHistory(item), [item]);
  return (
    <div className={styles.alertsDetail}>
      <div className={styles.alertsDetailHead}>
        <Sparkline
          values={rows.map((row) => row.value)}
          color="var(--status-color, var(--bench-series-1))"
        />
        <span className={styles.alertsDetailNote}>最近 {rows.length} 次构建的数值与基线</span>
        <button type="button" className={styles.button} onClick={() => onOpenChart(item)}>
          查看图表
        </button>
      </div>
      <div className={styles.tableWrap}>
        <table className={styles.table}>
          <thead>
            <tr>
              <th>构建</th>
              <th className={styles.num}>数值</th>
              <th className={styles.num}>基线</th>
              <th className={styles.num}>变化</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((row) => (
              <tr key={row.position} data-status={row.status}>
                <td>
                  #{row.buildIndex} · {row.date}
                </td>
                <td className={styles.num}>{formatValue(row.value, item.unit)}</td>
                <td className={styles.num}>{formatValue(row.baseline, item.unit)}</td>
                <td className={styles.num}>
                  <span className={styles.score} data-status={row.status}>
                    {row.delta === null ? '—' : formatPercent(row.delta)}
                  </span>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}

/** One alert row; clicking it opens the detail panel in place. */
function AlertRow({item, onOpenChart}) {
  const [open, setOpen] = useState(false);
  const detailId = `alert-detail-${item.key.replace(/[^a-zA-Z0-9]+/g, '-')}`;
  return (
    <li className={styles.alertsItem} data-status={item.status}>
      <div className={styles.alertsRow}>
        <button
          type="button"
          className={styles.alertsMain}
          aria-expanded={open}
          aria-controls={detailId}
          onClick={() => setOpen((value) => !value)}>
          <span className={styles.alertsTwisty} aria-hidden="true">
            {open ? '▾' : '▸'}
          </span>
          <StatusBadge status={item.status} />
          <span className={styles.alertsSource}>{item.sourceTitle}</span>
          <span className={styles.alertsCase}>{item.caseTitle}</span>
          <span className={styles.alertsMetric}>
            {item.groupTitle}
            <code>{item.seriesId}</code>
          </span>
          <span className={styles.alertsValues}>
            {formatValue(item.current, item.unit)} → {formatValue(item.baseline, item.unit)}{' '}
            {item.unit}
          </span>
          <Change item={item} />
        </button>
        <span className={styles.alertsBuild}>
          {item.date} · #{item.buildIndex} ·{' '}
          <a href={`${COMMIT_BASE}${item.revision}`} target="_blank" rel="noreferrer">
            {item.shortRevision}
          </a>
        </span>
      </div>
      {open && (
        <div className={styles.alertsDetailWrap} id={detailId}>
          <AlertDetail item={item} onOpenChart={onOpenChart} />
        </div>
      )}
    </li>
  );
}

/**
 * The alerts of one build date. The rows are only mounted while the group is
 * open, so a full history stays cheap: the newest group is open by default and
 * every other one waits for a click.
 */
function AlertGroup({group, defaultOpen, onOpenChart}) {
  const [open, setOpen] = useState(defaultOpen);
  return (
    <details
      className={styles.alertsGroup}
      open={open}
      onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className={styles.alertsGroupHead}>
        <span className={styles.alertsGroupDate}>{group.date}</span>
        <StatusCounts counts={group.counts} />
        <span className={styles.alertsGroupCount}>{group.items.length} 项</span>
      </summary>
      {open && (
        <ul className={styles.alertsList}>
          {group.items.map((item) => (
            <AlertRow key={item.key} item={item} onOpenChart={onOpenChart} />
          ))}
        </ul>
      )}
    </details>
  );
}

/**
 * Cross-source alert page: every metric of AxVisor and StarryOS whose change
 * against its baseline is larger than 5%, worst first.
 *
 * The default range is the newest build date of all sources; the quick ranges
 * and the date picker look further back. Alerts are grouped by build date,
 * newest first, and only the newest group is open. Everything is derived from
 * the loaded history through memoized pure functions, so switching a range
 * recomputes the list once instead of on every render.
 */
export default function AlertsBoard({sources, onOpenChart}) {
  const [range, setRange] = useState('latest');
  const [date, setDate] = useState('');

  const latestDate = useMemo(() => latestAlertDate(sources), [sources]);
  const dates = useMemo(() => alertDates(sources), [sources]);
  const alerts = useMemo(() => collectAlerts(sources, {range, date}), [sources, range, date]);
  const summary = useMemo(() => summarizeAlerts(alerts), [alerts]);
  const groups = useMemo(() => groupAlertsByDate(alerts), [alerts]);

  const pickRange = (value) => {
    setRange(value);
    setDate('');
  };

  const emptyText =
    date && !dates.includes(date)
      ? `${date} 没有构建。`
      : '所选范围内没有相对基线变化超过 5% 的指标。';

  return (
    <section className={`${styles.container} ${styles.alerts}`} aria-label="告警">
      <header className={styles.boardHead}>
        <h2 className={styles.boardTitle}>告警</h2>
        <p className={styles.boardLead}>
          AxVisor 与 StarryOS 中相对基线变化超过 5% 的指标：劣化超过 10% 为退化，劣化超过 5% 为关注，改善超过
          5% 为改善。最新一次构建的日期是 <strong>{latestDate || '—'}</strong>，默认显示这一天的告警。
        </p>
      </header>

      <div className={styles.alertsControls}>
        <div className={styles.field}>
          <span className={styles.fieldLabel}>时间范围</span>
          <div className={styles.segmented} role="group" aria-label="时间范围">
            {ALERT_RANGES.map((value) => (
              <button
                key={value}
                type="button"
                className={styles.segment}
                aria-pressed={date === '' && range === value}
                onClick={() => pickRange(value)}>
                {RANGE_LABELS[value]}
              </button>
            ))}
          </div>
        </div>
        <label className={styles.field}>
          <span className={styles.fieldLabel}>指定日期</span>
          <input
            className={styles.input}
            type="date"
            value={date}
            min={dates.at(-1) ?? ''}
            max={dates[0] ?? ''}
            aria-label="指定日期"
            onChange={(event) => setDate(event.target.value)}
          />
        </label>
        {date !== '' && (
          <button type="button" className={styles.button} onClick={() => setDate('')}>
            清除日期
          </button>
        )}
      </div>

      <div className={styles.alertsSummary}>
        <div className={styles.alertsSummaryRow}>
          <span className={styles.alertsSummaryLabel}>全部数据源</span>
          <StatusCounts counts={summary.counts} />
        </div>
        {summary.sources.map((source) => (
          <div className={styles.alertsSummaryRow} key={source.id}>
            <span className={styles.alertsSummaryLabel}>{source.title}</span>
            <StatusCounts counts={source.counts} />
          </div>
        ))}
      </div>

      {alerts.length === 0 ? (
        <div className={styles.state}>
          <h3 className={styles.stateTitle}>没有告警</h3>
          <p>{emptyText}</p>
        </div>
      ) : (
        groups.map((group, index) => (
          <AlertGroup
            key={group.date}
            group={group}
            defaultOpen={index === 0}
            onOpenChart={onOpenChart}
          />
        ))
      )}
    </section>
  );
}
