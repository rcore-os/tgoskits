import React, {useCallback, useEffect, useMemo, useState} from 'react';
import Link from '@docusaurus/Link';
import {useHistory, useLocation} from '@docusaurus/router';
import {usePluginData} from '@docusaurus/useGlobalData';
import Layout from '@theme/Layout';

import CaseSection from '../../components/benchmark/CaseSection';
import ControlBar from '../../components/benchmark/ControlBar';
import FilterBar from '../../components/benchmark/FilterBar';
import Overview from '../../components/benchmark/Overview';
import OverviewBoard from '../../components/benchmark/OverviewBoard';
import {STATUS_LABELS} from '../../components/benchmark/Status';
import styles from '../../components/benchmark/styles.module.css';
import useBenchmarkHistory from '../../hooks/useBenchmarkHistory';
import {
  chartAnchor,
  compareSeries,
  comparisonCsv,
  describeProvenance,
  readState,
  resolveView,
  selectSeries,
  summarizeComparisons,
  writeState,
} from '../../lib/benchmark/index.js';

const DIRECTION_LABELS = {higher: '越高越好', lower: '越低越好', neutral: '无方向'};
const WORST_FIRST = ['regressed', 'watch', 'improved', 'stable', 'new', 'absent'];
const WORKFLOW_URL = 'https://github.com/rcore-os/tgoskits/actions/workflows/benchmarks.yml';
const SOURCE_URL = 'https://github.com/rcore-os/tgoskits/tree/main/benchmarks';

function worstStatus(counts) {
  return WORST_FIRST.find((status) => counts[status] > 0) ?? 'neutral';
}

/** How much worse than the baseline a regression is, regardless of direction. */
function severity(item) {
  return item.direction === 'higher' ? -item.delta : item.delta;
}

function State({title, children}) {
  return (
    <div className={`${styles.container} ${styles.state}`}>
      <h2 className={styles.stateTitle}>{title}</h2>
      {children}
    </div>
  );
}

export default function BenchmarkPage() {
  const location = useLocation();
  const router = useHistory();
  const {status: loadStatus, sources, error, url, reload} = useBenchmarkHistory();
  const {checks} = usePluginData('tgoskits-benchmark');
  const [hidden, setHidden] = useState(() => new Set());

  const state = useMemo(() => readState(location.search), [location.search]);
  const view = useMemo(() => resolveView(state, sources), [state, sources]);
  // No source in the query string means the cross-source overview.
  const overview = state.source === '';
  const sourceId = view?.source.id ?? '';

  // Hidden series belong to one source; switching sources starts clean.
  useEffect(() => {
    setHidden(new Set());
  }, [sourceId]);

  const update = useCallback(
    (patch) => {
      const next = {...readState(location.search), ...patch};
      const nextSource = next.source
        ? (sources.find((item) => item.id === next.source) ?? sources[0])
        : null;
      if (nextSource) {
        next.source = nextSource.id;
      } else {
        // The overview is cross-source, so it carries no per-source state.
        next.build = '';
        next.base = 'auto';
        next.status = 'all';
        next.query = '';
        next.retired = false;
        next.cases = '';
        next.envs = '';
      }
      const latest = nextSource ? nextSource.builds[nextSource.builds.length - 1].id : '';
      router.replace({search: writeState(next, {build: latest})});
    },
    [location.search, router, sources],
  );

  const selectSource = useCallback(
    (id) =>
      update({
        source: id,
        build: '',
        base: 'auto',
        status: 'all',
        query: '',
        retired: false,
        cases: '',
        envs: '',
      }),
    [update],
  );

  /** Open one source with a single case selected. */
  const selectCase = useCallback(
    (row) =>
      update({
        source: row.sourceId,
        build: '',
        base: 'auto',
        status: 'all',
        query: '',
        retired: false,
        cases: row.caseId,
        envs: '',
      }),
    [update],
  );

  const comparisons = useMemo(() => {
    if (!view) return new Map();
    return new Map(
      view.source.series.map((series) => [
        series.id,
        compareSeries(series, view.currentIndex, view.referenceIndices),
      ]),
    );
  }, [view]);

  const provenance = useMemo(() => {
    const map = {};
    if (!view) return map;
    for (const benchmarkCase of view.source.cases) {
      map[benchmarkCase.id] = describeProvenance(benchmarkCase.id, checks);
    }
    return map;
  }, [view, checks]);

  const groupsById = useMemo(() => {
    const map = new Map();
    if (!view) return map;
    for (const benchmarkCase of view.source.cases) {
      for (const group of benchmarkCase.groups) map.set(group.id, group);
    }
    return map;
  }, [view]);

  const caseOptions = useMemo(() => {
    if (!view) return [];
    return view.source.cases.map((benchmarkCase) => {
      const items = benchmarkCase.seriesIds
        .map((seriesId) => comparisons.get(seriesId))
        .filter(Boolean);
      const present = items.filter((item) => item.current !== null);
      return {
        id: benchmarkCase.id,
        title: benchmarkCase.title,
        category: benchmarkCase.category,
        present: present.length > 0,
        status: worstStatus(summarizeComparisons(present).counts),
      };
    });
  }, [view, comparisons]);

  const environmentOptions = useMemo(() => {
    const map = new Map();
    for (const entry of Object.values(provenance)) {
      for (const environment of entry.environments) map.set(environment.id, environment);
    }
    return [...map.values()];
  }, [provenance]);

  const entries = useMemo(() => {
    if (!view) return [];
    return view.source.cases
      .map((benchmarkCase) => ({
        benchmarkCase,
        provenance: provenance[benchmarkCase.id],
        groups: selectSeries(benchmarkCase, comparisons, {
          retired: view.retired,
          status: view.status,
          query: view.query,
        }),
      }))
      .filter((entry) => {
        if (entry.groups.length === 0) return false;
        if (state.cases && entry.benchmarkCase.id !== state.cases) return false;
        if (
          state.envs &&
          !entry.provenance.environments.some((environment) => environment.id === state.envs)
        ) {
          return false;
        }
        return true;
      });
  }, [view, comparisons, provenance, state.cases, state.envs]);

  const visibleItems = useMemo(
    () =>
      entries
        .flatMap((entry) => entry.groups.flatMap((group) => group.items))
        .filter((item) => !hidden.has(item.seriesId)),
    [entries, hidden],
  );
  const summary = useMemo(() => summarizeComparisons(visibleItems), [visibleItems]);
  const regressions = useMemo(
    () =>
      visibleItems
        .filter((item) => item.status === 'regressed')
        .sort((left, right) => severity(right) - severity(left)),
    [visibleItems],
  );

  const toggleSeries = useCallback((seriesId) => {
    setHidden((current) => {
      const next = new Set(current);
      if (next.has(seriesId)) next.delete(seriesId);
      else next.add(seriesId);
      return next;
    });
  }, []);

  const showSeries = useCallback((seriesIds) => {
    setHidden((current) => {
      const next = new Set(current);
      for (const seriesId of seriesIds) next.delete(seriesId);
      return next.size === current.size ? current : next;
    });
  }, []);

  const jump = useCallback((item) => {
    const chart = document.getElementById(chartAnchor(item.series.groupId));
    const target = chart ?? document.getElementById(`case-${item.series.caseId}`);
    if (!target) return;
    target.scrollIntoView({behavior: 'smooth', block: 'center'});
    target.focus({preventScroll: true});
  }, []);

  const exportCsv = useCallback(() => {
    if (!view) return;
    const rows = visibleItems.map((item) => ({
      source: view.source.title,
      case: item.series.caseId,
      group: groupsById.get(item.series.groupId)?.title ?? item.series.groupId,
      metric: item.series.id,
      unit: item.series.unit,
      direction: DIRECTION_LABELS[item.direction],
      current: item.current,
      baseline: item.baseline,
      deltaPercent: item.delta === null ? null : Number((item.delta * 100).toFixed(2)),
      status: STATUS_LABELS[item.status] ?? item.status,
    }));
    const blob = new Blob([`\uFEFF${comparisonCsv(rows)}`], {type: 'text/csv;charset=utf-8'});
    const link = document.createElement('a');
    const href = URL.createObjectURL(blob);
    link.href = href;
    link.download = `tgoskits-benchmark-${view.source.id}-${view.currentBuild.date}.csv`;
    document.body.appendChild(link);
    link.click();
    link.remove();
    // Revoke after the click has been handled, so the download is not cancelled.
    setTimeout(() => URL.revokeObjectURL(href), 0);
  }, [view, visibleItems, groupsById]);

  const canReset =
    state.cases !== '' ||
    state.envs !== '' ||
    state.status !== 'all' ||
    state.query !== '' ||
    state.retired ||
    hidden.size > 0;

  const reset = useCallback(() => {
    setHidden(new Set());
    update({cases: '', envs: '', status: 'all', query: '', retired: false});
  }, [update]);

  const referenceIds = useMemo(
    () =>
      view ? view.referenceIndices.map((index) => view.source.builds[index].id) : [],
    [view],
  );

  return (
    <Layout
      title="性能基准"
      description="TGOSKits 每日性能基准结果：AxVisor 与 StarryOS 在 QEMU 和实体板卡上的吞吐、延迟与加速比趋势。">
      <main className={styles.page}>
        <header className={styles.hero}>
          <div className={`${styles.container} ${styles.heroInner}`}>
            <h1 className={styles.eyebrow}>Nightly Benchmarks</h1>
            {sources.length > 0 && (
              <div className={styles.heroMeta}>
                {sources.map((source) => (
                  <span className={styles.tag} key={source.id}>
                    {source.title}
                    <strong>{source.builds.length}</strong>
                    次构建 · 更新至
                    <strong>{source.builds[source.builds.length - 1].date}</strong>
                  </span>
                ))}
              </div>
            )}
            <div className={styles.heroLinks}>
              <a href={url}>原始数据 history.json</a>
              <a href={WORKFLOW_URL} target="_blank" rel="noreferrer">
                基准工作流
              </a>
              <Link to="/docs/ci/testing/benchmarks">基准验证说明</Link>
              <a href={SOURCE_URL} target="_blank" rel="noreferrer">
                benchmarks 目录
              </a>
            </div>
          </div>
        </header>

        {loadStatus === 'loading' && (
          <div className={`${styles.container} ${styles.skeleton}`} aria-busy="true">
            <div className={styles.skeletonRow} />
            <div className={styles.skeletonRow} />
            <div className={styles.skeletonRow} />
          </div>
        )}

        {loadStatus === 'error' && (
          <State title="基准数据加载失败">
            <p>
              无法读取 <a href={url}>history.json</a>：{error?.message ?? '未知错误'}。
            </p>
            <button type="button" className={styles.button} onClick={reload}>
              重试
            </button>
          </State>
        )}

        {loadStatus === 'ready' && !view && (
          <State title="暂无基准数据">
            <p>
              历史数据为空。基准工作流成功运行并发布后，这里会显示每次构建的结果。
            </p>
            <a href={WORKFLOW_URL} target="_blank" rel="noreferrer">
              查看基准工作流
            </a>
          </State>
        )}

        {loadStatus === 'ready' && view && (
          <ControlBar
            sources={sources}
            view={view}
            overview={overview}
            onSource={selectSource}
            onChange={update}
          />
        )}

        {loadStatus === 'ready' && view && overview && (
          <OverviewBoard sources={sources} onOpenSource={selectSource} onOpenCase={selectCase} />
        )}

        {loadStatus === 'ready' && view && !overview && (
          <>
            <Overview view={view} summary={summary} regressions={regressions} onJump={jump} />
            <FilterBar
              caseOptions={caseOptions}
              selectedCase={state.cases}
              onCase={(cases) => update({cases})}
              environmentOptions={environmentOptions}
              selectedEnv={state.envs}
              onEnv={(envs) => update({envs})}
              status={view.status}
              onStatus={(status) => update({status})}
              query={view.query}
              onQuery={(query) => update({query})}
              retired={view.retired}
              onRetired={(retired) => update({retired})}
              onReset={reset}
              canReset={canReset}
              onExport={exportCsv}
              exportCount={visibleItems.length}
            />
            <div className={styles.container}>
              {entries.length === 0 ? (
                <State title="没有符合筛选条件的指标">
                  <p>放宽状态、搜索词或用例筛选后重试。</p>
                  <button type="button" className={styles.button} onClick={reset}>
                    重置筛选
                  </button>
                </State>
              ) : (
                entries.map((entry) => (
                  <CaseSection
                    key={entry.benchmarkCase.id}
                    benchmarkCase={entry.benchmarkCase}
                    provenance={entry.provenance}
                    groups={entry.groups}
                    view={view.view}
                    windowBuilds={view.windowBuilds}
                    windowStart={view.windowStart}
                    currentIndex={view.currentIndex}
                    currentId={view.currentBuild.id}
                    referenceIds={referenceIds}
                    referenceIndices={view.referenceIndices}
                    hidden={hidden}
                    onToggle={toggleSeries}
                    onShowAll={() =>
                      showSeries(
                        entry.groups.flatMap((group) =>
                          group.items.map((item) => item.seriesId),
                        ),
                      )
                    }
                  />
                ))
              )}
              <p className={styles.footnote}>
                基线默认取当前构建之前最近 5 次构建的中位数，正常区间是这些构建的最小值到最大值；也可以改为上一次构建或任意一次构建。指标名称和单位由
                <code>scripts/test/ci_perf_report.py</code> 从各测例的结果行解析，
                <code>.github/ci/checks/benchmarks.toml</code> 说明每个用例在哪个架构或板卡上运行。
              </p>
            </div>
          </>
        )}

        <noscript>
          <div className={`${styles.container} ${styles.state}`}>
            本页在浏览器中读取 history.json 并绘制趋势，需要启用 JavaScript。原始数据可直接查看：
            <a href={url}>history.json</a>
          </div>
        </noscript>
      </main>
    </Layout>
  );
}
