/**
 * Read and write the view state stored in the page query string.
 *
 * Only values that differ from the resolved defaults are written, so a shared
 * link stays short while still reproducing the exact view.
 */

export const VIEW_DEFAULTS = {
  window: '10',
  view: 'charts',
  status: 'all',
  query: '',
  retired: false,
  cases: '',
  envs: '',
  cat: '',
  page: '',
};

/** The pages the query string can ask for besides a source or the overview. */
export const PAGES = ['', 'alerts'];

/** One id, or an empty string. A link that still lists several keeps the first. */
function readOne(params, key) {
  const raw = params.get(key);
  if (!raw) return '';
  return raw.split(',')[0].trim();
}

export function readState(search) {
  const params = new URLSearchParams(search ?? '');
  const page = params.get('page') ?? '';
  return {
    source: params.get('source') ?? '',
    build: params.get('build') ?? '',
    window: params.get('window') ?? VIEW_DEFAULTS.window,
    view: params.get('view') ?? VIEW_DEFAULTS.view,
    status: params.get('status') ?? VIEW_DEFAULTS.status,
    query: params.get('q') ?? '',
    retired: params.get('retired') === '1',
    cases: readOne(params, 'cases'),
    envs: readOne(params, 'envs'),
    cat: readOne(params, 'cat'),
    // An unknown page falls back to the source view, never to a broken one.
    page: PAGES.includes(page) ? page : VIEW_DEFAULTS.page,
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
  if (state.page) put('page', state.page);
  // The source is always explicit so a shared link names the system it shows.
  if (state.source) put('source', state.source);
  if (state.build && state.build !== fallback.build) put('build', state.build);
  if (state.window !== fallback.window) put('window', state.window);
  if (state.view !== fallback.view) put('view', state.view);
  if (state.status !== fallback.status) put('status', state.status);
  if (state.query) put('q', state.query);
  if (state.retired) put('retired', '1');
  if (state.cases) put('cases', state.cases);
  if (state.envs) put('envs', state.envs);
  if (state.cat) put('cat', state.cat);
  return parts.join('&');
}
