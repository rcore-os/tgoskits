import React, {useMemo} from 'react';

import styles from './styles.module.css';
import ChartCard from './ChartCard';
import {OriginTag, SummaryLine} from './Status';
import {ComparisonTable, TrendTable} from './Tables';
import {
  categoryTitle,
  formatUnit,
  groupTitle,
  summarizeComparisons,
} from '../../lib/benchmark/index.js';

const SOURCE_BASE = 'https://github.com/rcore-os/tgoskits/tree/main/';

/** One benchmark case: provenance, then charts or tables. */
export default function CaseSection({
  benchmarkCase,
  provenance,
  groups,
  view,
  windowBuilds,
  windowStart,
  currentIndex,
  currentId,
  hidden,
  onToggle,
  onShowAll,
}) {
  const summary = summarizeComparisons(groups.flatMap((entry) => entry.items));
  const someHidden = groups.some((entry) =>
    entry.items.some((item) => hidden.has(item.seriesId)),
  );
  const shared = {windowBuilds, windowStart, currentId, hidden};

  // Charts of one measurement path and unit belong together: the four
  // percentiles of a wakeup scenario, the four block sizes of one direction.
  // Different units stay in separate sections, and both keep the order of the
  // case and the title of their path.
  const chartGroups = useMemo(() => {
    const byPathAndUnit = new Map();
    for (const entry of groups) {
      const unit = entry.group.unit;
      const key = `${entry.group.path}|${unit}`;
      if (!byPathAndUnit.has(key)) {
        byPathAndUnit.set(key, {
          key,
          title: groupTitle(benchmarkCase.id, entry.group.subPath),
          unit,
          charts: [],
        });
      }
      byPathAndUnit.get(key).charts.push(entry);
    }
    return [...byPathAndUnit.values()];
  }, [groups, benchmarkCase.id]);

  return (
    <section className={styles.caseSection} id={`case-${benchmarkCase.id}`}>
      <header className={styles.caseHead}>
        <div className={styles.caseTitleRow}>
          <h3 className={styles.caseTitle}>{benchmarkCase.title}</h3>
          <span className={styles.caseCategory}>{categoryTitle(benchmarkCase.category)}</span>
          <OriginTag caseId={benchmarkCase.id} />
          <span className={styles.caseId}>{benchmarkCase.id}</span>
        </div>
        <p className={styles.caseDescription}>{benchmarkCase.description}</p>
        <div className={styles.caseMeta}>
          {provenance.environments.map((environment) => (
            <span className={styles.tag} key={environment.id}>
              {environment.label}
            </span>
          ))}
          {provenance.checks.map((check) => (
            <span className={styles.tag} key={check.id} title={check.id}>
              {check.name}
            </span>
          ))}
          {provenance.source && (
            <a
              className={styles.tag}
              href={`${SOURCE_BASE}${provenance.source}`}
              target="_blank"
              rel="noreferrer">
              {provenance.source}
            </a>
          )}
        </div>
        <div className={styles.caseSummary}>
          <SummaryLine summary={summary} />
          {someHidden && (
            <button type="button" className={styles.linkButton} onClick={onShowAll}>
              显示全部指标
            </button>
          )}
        </div>
      </header>

      {view === 'charts' ? (
        <div className={styles.chartGroups}>
          {chartGroups.map((entry) => (
            <section className={styles.chartGroup} key={entry.key}>
              <header className={styles.chartGroupHead}>
                <h4 className={styles.chartGroupTitle}>{entry.title}</h4>
                <span className={styles.chartGroupMeta}>
                  {entry.charts.length} 张图 · {formatUnit(entry.unit)}
                </span>
              </header>
              <div className={styles.chartGrid}>
                {entry.charts.map(({group, items}) => (
                  <ChartCard
                    key={group.id}
                    group={group}
                    items={items}
                    currentIndex={currentIndex}
                    onToggle={onToggle}
                    {...shared}
                  />
                ))}
              </div>
            </section>
          ))}
        </div>
      ) : (
        <div className={styles.tables}>
          <div>
            <h4 className={styles.tableTitle}>与基线对比</h4>
            <ComparisonTable groups={groups} {...shared} />
          </div>
          {groups.map(({group, items}) => (
            <details className={styles.details} key={group.id}>
              <summary>
                {group.title} · 每次构建的数值
              </summary>
              <div className={styles.detailsBody}>
                <TrendTable group={group} items={items} {...shared} />
              </div>
            </details>
          ))}
        </div>
      )}
    </section>
  );
}
