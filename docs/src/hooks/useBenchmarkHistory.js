import {useCallback, useEffect, useState} from 'react';
import useBaseUrl from '@docusaurus/useBaseUrl';

import {normalizeHistory} from '../lib/benchmark/index.js';

/**
 * Load the published benchmark history once and normalize it.
 * The page is static, so the data is fetched at runtime from the same
 * directory the page is served from.
 */
export default function useBenchmarkHistory() {
  const url = useBaseUrl('/benchmark/history.json');
  const [state, setState] = useState({status: 'loading', sources: [], error: null});
  const [attempt, setAttempt] = useState(0);
  const reload = useCallback(() => setAttempt((value) => value + 1), []);

  useEffect(() => {
    let cancelled = false;
    setState((current) => ({...current, status: 'loading', error: null}));
    fetch(url, {cache: 'no-cache'})
      .then((response) => {
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        return response.json();
      })
      .then((raw) => {
        if (cancelled) return;
        setState({status: 'ready', sources: normalizeHistory(raw), error: null});
      })
      .catch((cause) => {
        if (cancelled) return;
        setState({status: 'error', sources: [], error: cause});
      });
    return () => {
      cancelled = true;
    };
  }, [url, attempt]);

  return {...state, url, reload};
}
