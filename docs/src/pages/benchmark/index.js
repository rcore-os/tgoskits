import React, {useCallback, useEffect, useMemo, useRef, useState} from 'react';
import {useHistory, useLocation} from '@docusaurus/router';
import {usePluginData} from '@docusaurus/useGlobalData';
import Layout from '@theme/Layout';

import AlertsBoard from '../../components/benchmark/AlertsBoard';
import CaseSection from '../../components/benchmark/CaseSection';
import ControlBar from '../../components/benchmark/ControlBar';
import FilterBar from '../../components/benchmark/FilterBar';
import Overview from '../../components/benchmark/Overview';
import OverviewBoard from '../../components/benchmark/OverviewBoard';
import SideNav from '../../components/benchmark/SideNav';
import {STATUS_LABELS} from '../../components/benchmark/Status';
import styles from '../../components/benchmark/styles.module.css';
import useBenchmarkHistory from '../../hooks/useBenchmarkHistory';
import {
  caseCategories,
  chartAnchor,
  compareSeries,
  comparisonCsv,
  describeProvenance,
  matchesCategory,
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
const NAV_ID = 'benchmark-side-nav';
const DOCS_URL = '/docs/ci/testing/benchmarks';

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
  const [navOpen, setNavOpen] = useState(false);

  const state = useMemo(() => readState(location.search), [location.search]);
  const view = useMemo(() => resolveView(state, sources), [state, sources]);
  // The alert page is cross-source like the overview, which is what an empty
  // `source` means; a source page is the only one that shows one source.
  const alerts = state.page === 'alerts';
  const overview = !alerts && state.source === '';
  const mode = alerts ? 'alerts' : overview ? 'overview' : 'source';
  const sourceId = mode === 'source' ? (view?.source.id ?? '') : '';
  // A chart the page is asked to scroll to once it has been rendered.
  const pendingAnchor = useRef(null);
  const heroRef = useRef(null);

  // The links that used to sit in the hero now live under 更多 in the tree.
  const navLinks = useMemo(
    () => [
      {label: '原始数据 history.json', href: url, external: true},
      {label: '基准工作流', href: WORKFLOW_URL, external: true},
      {label: '基准验证说明', href: DOCS_URL},
      {label: 'benchmarks 目录', href: SOURCE_URL, external: true},
    ],
    [url],
  );

  // The sidebar starts under the hero and pins to the navbar once the hero has
  // scrolled away, so it never reaches the top of the window while the hero is
  // still in view. Its bottom stays on the window, so the border runs through.
  useEffect(() => {
    const nav = document.getElementById(NAV_ID);
    const hero = heroRef.current;
    if (!nav || !hero) return undefined;
    const place = () => {
      const navbar = document.querySelector('.navbar');
      const navbarHeight = navbar ? navbar.getBoundingClientRect().height : 0;
      const heroBottom = hero.getBoundingClientRect().bottom;
      nav.style.setProperty('--bench-sidenav-top', `${Math.max(navbarHeight, heroBottom)}px`);
    };
    place();
    window.addEventListener('scroll', place, {passive: true});
    window.addEventListener('resize', place);
    return () => {
      window.removeEventListener('scroll', place);
      window.removeEventListener('resize', place);
      nav.style.removeProperty('--bench-sidenav-top');
    };
    // The tree only exists once the data is ready, so this runs again then.
  }, [loadStatus, view]);

  // Hidden series belong to one source; switching sources starts clean.
  useEffect(() => {
    setHidden(new Set());
  }, [sourceId]);

  // The pinned sidebar owns the left of the window, so the site footer has to
  // keep clear of it. The class lives only while this page is mounted, which
  // leaves every other page untouched.
  useEffect(() => {
    document.body.classList.add(NAV_ID);
    return () => document.body.classList.remove(NAV_ID);
  }, []);

  const update = useCallback(
    (patch) => {
      const next = {...readState(location.search), ...patch};
      const nextSource =
        next.page === 'alerts' || !next.source
          ? null
          : (sources.find((item) => item.id === next.source) ?? sources[0] ?? null);
      if (nextSource) {
        next.page = '';
        next.source = nextSource.id;
      } else {
        // The overview and the alert page are cross-source, so they carry no
        // per-source state.
        next.source = '';
        next.build = '';
        next.status = 'all';
        next.query = '';
        next.retired = false;
        next.cases = '';
        next.envs = '';
        next.cat = '';
      }
      const latest = nextSource ? nextSource.builds[nextSource.builds.length - 1].id : '';
      router.replace({search: writeState(next, {build: latest})});
    },
    [location.search, router, sources],
  );

  const selectSource = useCallback(
    (id) =>
      update({
        page: '',
        source: id,
        build: '',
        status: 'all',
        query: '',
        retired: false,
        cases: '',
        envs: '',
        cat: '',
      }),
    [update],
  );

  /** The cross-source overview and the cross-source alert page. */
  const selectOverview = useCallback(() => update({page: '', source: ''}), [update]);
  const selectAlerts = useCallback(() => update({page: 'alerts', source: ''}), [update]);

  /** Open one source with a single case selected. */
  const selectCase = useCallback(
    (row) =>
      update({
        page: '',
        source: row.sourceId,
        build: '',
        status: 'all',
        query: '',
        retired: false,
        cases: row.caseId,
        envs: '',
        cat: '',
      }),
    [update],
  );

  /** Close the drawer once a choice is made, so the content is visible again. */
  const closeNav = useCallback(() => setNavOpen(false), []);

  // Opening a branch of the tree keeps the drawer open, because the reader has
  // to see what appeared; only a choice that leaves the tree closes it.
  const selectSourceFromNav = useCallback(
    (id) => selectSource(id),
    [selectSource],
  );

  const selectOverviewFromNav = useCallback(() => {
    selectOverview();
    setNavOpen(false);
  }, [selectOverview]);

  const selectAlertsFromNav = useCallback(() => {
    selectAlerts();
    setNavOpen(false);
  }, [selectAlerts]);

  useEffect(() => {
    if (!navOpen) return undefined;
    const onKey = (event) => {
      if (event.key === 'Escape') setNavOpen(false);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [navOpen]);

  const comparisons = useMemo(() => {
    if (!view) return new Map();
    return new Map(
      view.source.series.map((series) => [series.id, compareSeries(series, view.currentIndex)]),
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

  // The selected category stays listed even when the chosen build measures
  // none of its cases, so the tree still shows where the page is filtered to.
  const categories = useMemo(
    () => caseCategories(caseOptions, {selected: state.cat}),
    [caseOptions, state.cat],
  );

  /** Switch the category, dropping a selected case that is no longer listed. */
  const selectCategory = useCallback(
    (cat) => {
      const selected = caseOptions.find((option) => option.id === state.cases);
      const keep = selected && matchesCategory(selected.category, cat);
      update({cat, cases: keep ? state.cases : ''});
    },
    [update, caseOptions, state.cases],
  );

  /** Select a case and jump to it; selecting it again clears the selection. */
  const toggleCase = useCallback(
    (caseId) => {
      update({cases: state.cases === caseId ? '' : caseId});
      setNavOpen(false);
    },
    [update, state.cases],
  );

  /**
   * Leave the alert page for the chart of one alert: the source of the alert,
   * the build it was raised on and its case, with every filter cleared. The
   * scroll happens once the chart exists, through `pendingAnchor`.
   */
  const openChart = useCallback(
    (alert) => {
      pendingAnchor.current = {groupId: alert.groupId, caseId: alert.caseId};
      update({
        page: '',
        source: alert.sourceId,
        build: alert.buildId,
        status: 'all',
        query: '',
        retired: false,
        cases: alert.caseId,
        envs: '',
        cat: '',
      });
    },
    [update],
  );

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
        if (!matchesCategory(entry.benchmarkCase.category, state.cat)) return false;
        if (
          state.envs &&
          !entry.provenance.environments.some((environment) => environment.id === state.envs)
        ) {
          return false;
        }
        return true;
      });
  }, [view, comparisons, provenance, state.cases, state.envs, state.cat]);

  // Selecting a case in the navigation jumps to its section; the sticky bar
  // is kept clear by the scroll margin of the section. Coming from an alert
  // jumps to the chart itself and falls back to the case section.
  useEffect(() => {
    if (mode !== 'source' || !state.cases) return;
    const anchor = pendingAnchor.current?.caseId === state.cases ? pendingAnchor.current : null;
    pendingAnchor.current = null;
    let frames = 0;
    let handle = null;
    // The chart can still be mounting when the state settles, so the lookup
    // is retried for a short while instead of giving up on the first miss.
    const land = () => {
      const chart = anchor ? document.getElementById(chartAnchor(anchor.groupId)) : null;
      const target = chart ?? document.getElementById(`case-${state.cases}`);
      if (!target) {
        if (frames >= 60) return;
        frames += 1;
        handle = requestAnimationFrame(land);
        return;
      }
      // An alert jumps at once: a smooth scroll can still be travelling when
      // the reader looks at the page, which reads as "the jump did not land".
      target.scrollIntoView({
        behavior: anchor ? 'auto' : 'smooth',
        block: anchor ? 'center' : 'start',
      });
      if (anchor) target.focus({preventScroll: true});
    };
    land();
    return () => {
      if (handle !== null) cancelAnimationFrame(handle);
    };
  }, [mode, state.cases, sourceId, entries]);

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
    state.cat !== '' ||
    state.status !== 'all' ||
    state.query !== '' ||
    state.retired ||
    hidden.size > 0;

  const reset = useCallback(() => {
    setHidden(new Set());
    update({cat: '', cases: '', envs: '', status: 'all', query: '', retired: false});
  }, [update]);

  return (
    <Layout
      title="性能基准"
      description="TGOSKits 每日性能基准结果：AxVisor 与 StarryOS 在 QEMU 和实体板卡上的吞吐、延迟与加速比趋势。">
      <main className={styles.page}>
        <header className={styles.hero} ref={heroRef}>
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
          <div className={styles.shell}>
            <SideNav
              id={NAV_ID}
              sources={sources}
              mode={mode}
              currentSourceId={sourceId}
              onOverview={selectOverviewFromNav}
              onAlerts={selectAlertsFromNav}
              onSource={selectSourceFromNav}
              categories={categories}
              caseOptions={caseOptions}
              selectedCategory={state.cat}
              onCategory={selectCategory}
              selectedCase={state.cases}
              onCase={toggleCase}
              retired={view.retired}
              open={navOpen}
              onClose={closeNav}
              links={navLinks}
            />

            <div className={styles.content}>
              {mode === 'source' && <ControlBar view={view} onChange={update} />}

              {alerts ? (
                <AlertsBoard sources={sources} onOpenChart={openChart} />
              ) : overview ? (
                <OverviewBoard
                  sources={sources}
                  onOpenSource={selectSource}
                  onOpenCase={selectCase}
                />
              ) : (
                <>
                  <Overview view={view} summary={summary} regressions={regressions} onJump={jump} />
                  <FilterBar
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
                      基线取每条折线截至当前构建的最近 10 个有效数据点（含当前这次），去掉一个最大值和一个最小值后求平均；有效点不足 10 个就有几个算几个，只有
                      1~2 个时不去极值直接求平均。相对基线劣化超过 10% 标为退化、超过 5% 标为关注，改善超过 5% 标为改善，其余视为持平。指标名称和单位由
                      <code>scripts/test/ci_perf_report.py</code> 从各测例的结果行解析，
                      <code>.github/ci/checks/benchmarks.toml</code> 说明每个用例在哪个架构或板卡上运行。
                    </p>
                  </div>
                </>
              )}
            </div>

            <button
              type="button"
              className={styles.navToggle}
              aria-expanded={navOpen}
              aria-controls={NAV_ID}
              onClick={() => setNavOpen((open) => !open)}>
              导航
            </button>
            {navOpen && <div className={styles.navBackdrop} onClick={closeNav} />}
          </div>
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
