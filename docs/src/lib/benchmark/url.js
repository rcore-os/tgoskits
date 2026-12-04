/**
 * Read and write the view state stored in the page query string.
 *
 * Only values that differ from the resolved defaults are written, so a shared
 * link stays short while still reproducing the exact view.
 */

export const VIEW_DEFAULTS = {
  base: 'auto',
  window: '10',
  view: 'charts',
  status: 'all',
  query: '',
  retired: false,
  cases: [],
  envs: [],
};

function readList(params, key) {
  const raw = params.get(key);
  if (!raw) return [];
  return [...new Set(raw.split(',').map((item) => item.trim()).filter(Boolean))];
}

export function readState(search) {
  const params = new URLSearchParams(search ?? '');
  return {
    source: params.get('source') ?? '',
    build: params.get('build') ?? '',
    base: params.get('base') ?? VIEW_DEFAULTS.base,
    window: params.get('window') ?? VIEW_DEFAULTS.window,
    view: params.get('view') ?? VIEW_DEFAULTS.view,
    status: params.get('status') ?? VIEW_DEFAULTS.status,
    query: params.get('q') ?? '',
    retired: params.get('retired') === '1',
    cases: readList(params, 'cases'),
    envs: readList(params, 'envs'),
  };
}

/**
 * Percent-encode a value for the query string, keeping `:` and `,` readable.
 * Both are legal query characters, and build ids and environment ids use them.
 */
function encode(value) {
  return encodeURIComponent(value).replace(/%3A/gi, ':').replace(/%2C/gi, ',');
}

/**
 * Serialize the state. `defaults.source` and `defaults.build` are the values
 * the page resolves when the query string leaves them out.
 */
export function writeState(state, defaults = {}) {
  const fallback = {...VIEW_DEFAULTS, ...defaults};
  const parts = [];
  const put = (key, value) => parts.push(`${key}=${encode(value)}`);
  // The source is always explicit so a shared link names the system it shows.
  if (state.source) put('source', state.source);
  if (state.build && state.build !== fallback.build) put('build', state.build);
  if (state.base !== fallback.base) put('base', state.base);
  if (state.window !== fallback.window) put('window', state.window);
  if (state.view !== fallback.view) put('view', state.view);
  if (state.status !== fallback.status) put('status', state.status);
  if (state.query) put('q', state.query);
  if (state.retired) put('retired', '1');
  if (state.cases.length > 0) put('cases', state.cases.join(','));
  if (state.envs.length > 0) put('envs', state.envs.join(','));
  return parts.join('&');
}
