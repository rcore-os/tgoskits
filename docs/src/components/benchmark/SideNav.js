import React, {useEffect, useMemo, useRef, useState} from 'react';
import Link from '@docusaurus/Link';

import styles from './styles.module.css';
import {navCases} from '../../lib/benchmark/index.js';

const OPEN = '▾';
const CLOSED = '▸';

/**
 * Left navigation as a tree: overview, alerts and one entry per data source.
 *
 * A source opens its categories, a category opens its cases, and every row is
 * a button, so the whole tree works from the keyboard. The path the page is
 * on is expanded by default and the selected rows carry `aria-current`;
 * parents carry `aria-expanded`. Indentation is one step per level and there
 * are no connector lines.
 *
 * Clicking a source switches to it and opens it; clicking the source the page
 * already shows only opens or closes it, so a collapse never drops the
 * selection. Clicking a category filters the page to it and opens it; clicking
 * the selected category again only opens or closes its cases. Clicking a case
 * selects it and scrolls to its section, and clicking it again clears it.
 *
 * On narrow screens the same element is a drawer: `open` decides whether it is
 * reachable, and `onClose` closes it after a choice or an Escape key. Opening
 * a branch keeps the drawer open, because the reader has to see what appeared.
 */
export default function SideNav({
  id,
  sources,
  mode,
  currentSourceId,
  onOverview,
  onAlerts,
  onSource,
  categories,
  caseOptions,
  selectedCategory,
  onCategory,
  onAllCategories,
  selectedCase,
  onCase,
  retired,
  open,
  onClose,
  links = [],
}) {
  const sourcePage = mode === 'source';
  const [expandedSource, setExpandedSource] = useState(sourcePage ? currentSourceId : '');
  const [expandedCategories, setExpandedCategories] = useState(() => new Set());
  const [moreOpen, setMoreOpen] = useState(false);
  const sourceRef = useRef(currentSourceId);

  // Arriving on a source — by click or through a link — opens its categories.
  useEffect(() => {
    setExpandedSource(sourcePage ? currentSourceId : '');
  }, [sourcePage, currentSourceId]);

  const selectedCaseCategory = useMemo(
    () => caseOptions.find((option) => option.id === selectedCase)?.category ?? '',
    [caseOptions, selectedCase],
  );

  // The path to the selection is always open; switching source starts over.
  useEffect(() => {
    const switched = sourceRef.current !== currentSourceId;
    sourceRef.current = currentSourceId;
    const path = [selectedCategory, selectedCaseCategory].filter(Boolean);
    setExpandedCategories((current) => {
      const next = switched ? new Set() : new Set(current);
      for (const category of path) next.add(category);
      if (!switched && next.size === current.size) return current;
      return next;
    });
  }, [currentSourceId, selectedCategory, selectedCaseCategory]);

  const toggleSource = (sourceId) => {
    if (sourcePage && sourceId === currentSourceId) {
      setExpandedSource((current) => (current === sourceId ? '' : sourceId));
      return;
    }
    setExpandedSource(sourceId);
    onSource(sourceId);
  };

  const toggleCategory = (categoryId) => {
    if (selectedCategory !== categoryId) {
      setExpandedCategories((current) => new Set(current).add(categoryId));
      onCategory(categoryId);
      return;
    }
    setExpandedCategories((current) => {
      const next = new Set(current);
      if (next.has(categoryId)) next.delete(categoryId);
      else next.add(categoryId);
      return next;
    });
  };

  return (
    <nav
      className={styles.sideNav}
      id={id}
      aria-label="性能看板导航"
      data-open={open ? 'true' : 'false'}>
      <ul className={styles.treeList}>
        <li>
          <button
            type="button"
            className={styles.treeRow}
            aria-current={mode === 'overview' ? 'true' : undefined}
            onClick={onOverview}>
            <span className={styles.treeTwisty} aria-hidden="true" />
            <span className={styles.treeLabel}>总览</span>
          </button>
        </li>

        {sources.map((source) => {
          const current = sourcePage && source.id === currentSourceId;
          const expanded = current && expandedSource === source.id;
          return (
            <li key={source.id}>
              <button
                type="button"
                className={styles.treeRow}
                aria-current={current ? 'true' : undefined}
                aria-expanded={expanded}
                onClick={() => toggleSource(source.id)}>
                <span className={styles.treeTwisty} aria-hidden="true">
                  {expanded ? OPEN : CLOSED}
                </span>
                <span className={styles.treeLabel}>{source.title}</span>
                <span className={styles.treeCount}>{source.builds.length}</span>
              </button>

              {expanded && (
                <ul className={styles.treeList}>
                  <li>
                    <button
                      type="button"
                      className={styles.treeRow}
                      aria-current={selectedCategory === '' ? 'true' : undefined}
                      onClick={onAllCategories}>
                      <span className={styles.treeTwisty} aria-hidden="true" />
                      <span className={styles.treeLabel}>全部</span>
                      <span className={styles.treeCount}>
                        {
                          navCases(caseOptions, '', {
                            retired,
                            selected: selectedCase,
                          }).length
                        }
                      </span>
                    </button>
                  </li>
                  {categories.length === 0 && (
                    <li>
                      <p className={styles.treeNote}>当前构建没有可显示的分类。</p>
                    </li>
                  )}
                  {categories.map((category) => {
                    const casesOpen = expandedCategories.has(category.id);
                    const cases = navCases(caseOptions, category.id, {
                      retired,
                      selected: selectedCase,
                    });
                    return (
                      <li key={category.id}>
                        <button
                          type="button"
                          className={styles.treeRow}
                          aria-current={selectedCategory === category.id ? 'true' : undefined}
                          aria-expanded={casesOpen}
                          onClick={() => toggleCategory(category.id)}>
                          <span className={styles.treeTwisty} aria-hidden="true">
                            {casesOpen ? OPEN : CLOSED}
                          </span>
                          <span className={styles.treeLabel}>{category.title}</span>
                          {category.count > 0 ? (
                            <span className={styles.treeCount}>{category.count}</span>
                          ) : (
                            <span className={styles.treeNote}>该构建无数据</span>
                          )}
                        </button>

                        {casesOpen && (
                          <ul className={styles.treeList}>
                            {cases.length === 0 && (
                              <li>
                                <p className={styles.treeNote}>该构建下这个分类没有用例。</p>
                              </li>
                            )}
                            {cases.map((option) => (
                              <li key={option.id}>
                                <button
                                  type="button"
                                  className={styles.treeRow}
                                  aria-current={selectedCase === option.id ? 'true' : undefined}
                                  title={option.present ? undefined : '当前构建没有测量该用例'}
                                  onClick={() => onCase(option.id)}>
                                  <span className={styles.treeTwisty} aria-hidden="true" />
                                  <span className={styles.dot} data-status={option.status} />
                                  <span className={styles.treeLabel}>{option.title}</span>
                                  {!option.present && (
                                    <span className={styles.treeNote}>该构建无数据</span>
                                  )}
                                </button>
                              </li>
                            ))}
                          </ul>
                        )}
                      </li>
                    );
                  })}
                </ul>
              )}
            </li>
          );
        })}

        <li>
          <button
            type="button"
            className={styles.treeRow}
            aria-current={mode === 'alerts' ? 'true' : undefined}
            onClick={onAlerts}>
            <span className={styles.treeTwisty} aria-hidden="true" />
            <span className={styles.treeLabel}>告警</span>
          </button>
        </li>

        {links.length > 0 && (
          <li>
            <button
              type="button"
              className={styles.treeRow}
              aria-expanded={moreOpen}
              onClick={() => setMoreOpen((current) => !current)}>
              <span className={styles.treeTwisty} aria-hidden="true">
                {moreOpen ? OPEN : CLOSED}
              </span>
              <span className={styles.treeLabel}>更多</span>
            </button>

            {moreOpen && (
              <ul className={styles.treeList}>
                {links.map((link) => (
                  <li key={link.label}>
                    {link.external ? (
                      <a
                        className={styles.treeLink}
                        href={link.href}
                        target="_blank"
                        rel="noreferrer">
                        <span className={styles.treeTwisty} aria-hidden="true" />
                        <span className={styles.treeLabel}>{link.label}</span>
                      </a>
                    ) : (
                      <Link className={styles.treeLink} to={link.href}>
                        <span className={styles.treeTwisty} aria-hidden="true" />
                        <span className={styles.treeLabel}>{link.label}</span>
                      </Link>
                    )}
                  </li>
                ))}
              </ul>
            )}
          </li>
        )}
      </ul>

      <button type="button" className={styles.navClose} onClick={onClose}>
        收起导航
      </button>
    </nav>
  );
}
