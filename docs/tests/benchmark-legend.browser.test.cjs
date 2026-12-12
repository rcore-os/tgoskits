// Run with yarn test:browser so the fixture, preview, and Chrome belong to this test.
const assert = require('node:assert/strict');
const {spawn} = require('node:child_process');
const {mkdir, mkdtemp, readFile, rm} = require('node:fs/promises');
const {tmpdir} = require('node:os');
const {join} = require('node:path');
const test = require('node:test');
const {setTimeout: delay} = require('node:timers/promises');

const send = 'ivshmem-roundtrip/linux-send/256KiB';
const receive = 'ivshmem-roundtrip/linux-receive/256KiB';
const history = {
  axvisor: [100, 81].map((value, index) => ({
    date: `2026-01-0${index + 1}`,
    revision: index ? 'bbbbbbbbbbbb' : 'aaaaaaaaaaaa',
    metrics: [
      {name: send, unit: 'MiB/s', value},
      {name: receive, unit: 'MiB/s', value: 100},
    ],
  })),
};

async function until(label, probe, signal) {
  const end = Date.now() + 10_000;
  do {
    signal.throwIfAborted();
    const value = await probe();
    if (value) return value;
    await delay(50, undefined, {signal});
  } while (Date.now() < end);
  throw new Error(`Timed out waiting for ${label}`);
}

// One browser socket and one attached tab. This only multiplexes CDP replies
// and forwards the download / fixture events needed by this regression.
function connect(endpoint, signal, onEvent) {
  const socket = new WebSocket(endpoint);
  const pending = new Map();
  let id = 0;
  const fail = (error) => {
    for (const call of pending.values()) call.reject(error);
  };
  socket.addEventListener('close', () => fail(new Error('Chrome closed the CDP socket')));
  socket.addEventListener('message', ({data}) => {
    const message = JSON.parse(data);
    if (message.id) {
      const call = pending.get(message.id);
      if (message.error) call?.reject(new Error(`${call.method}: ${message.error.message}`));
      else call?.resolve(message.result);
    } else {
      onEvent(message);
    }
  });
  async function command(method, params = {}, sessionId) {
    signal.throwIfAborted();
    assert.equal(socket.readyState, WebSocket.OPEN, `CDP socket is not open: ${method}`);
    const callId = ++id;
    const timeout = AbortSignal.any([signal, AbortSignal.timeout(5_000)]);
    let abort;
    try {
      return await new Promise((resolve, reject) => {
        pending.set(callId, {resolve, reject, method});
        abort = () => reject(new Error(`CDP command interrupted: ${method}`, {cause: timeout.reason}));
        timeout.addEventListener('abort', abort, {once: true});
        socket.send(JSON.stringify({id: callId, method, params, sessionId}));
      });
    } finally {
      timeout.removeEventListener('abort', abort);
      pending.delete(callId);
    }
  }
  return {socket, command};
}

test('hiding source chart series does not filter comparisons or the CSV download', async () => {
  const url = new URL(process.env.BENCHMARK_URL);
  assert.equal(url.href, `http://127.0.0.1:${url.port}/tgoskits/benchmark`, 'Expected only the loopback preview URL');
  const historyUrl = new URL(`${url.pathname}/history.json`, url).href;
  url.search = new URLSearchParams({source: 'axvisor', cases: 'ivshmem-roundtrip'});
  const browser = process.env.BENCHMARK_CHROMIUM;
  assert.ok(browser?.startsWith('/'), 'Run through yarn test:browser with a local Chrome binary');
  const sandboxOverride = process.env.BENCHMARK_CHROMIUM_NO_SANDBOX;
  assert.ok(!sandboxOverride || (sandboxOverride === '1' && process.getuid() === 0),
    'The explicit sandbox override is only for trusted, isolated root containers');

  const root = await mkdtemp(join(tmpdir(), 'benchmark-chrome-'));
  const profile = join(root, 'profile');
  const downloads = join(root, 'downloads');
  const controller = new AbortController();
  const {signal} = controller;
  const interrupted = () => controller.abort(new Error('Browser regression interrupted'));
  process.once('SIGINT', interrupted);
  process.once('SIGTERM', interrupted);
  let chrome, exited, socket, ipcDir;
  try {
    await mkdir(downloads);
    // Chrome's Linux singleton socket must fit in sockaddr_un even if TMPDIR is long.
    ipcDir = await mkdtemp('/tmp/benchmark-ipc-');
    chrome = spawn(browser, [
      '--headless', '--no-first-run', '--no-default-browser-check',
      '--disable-background-networking', '--no-proxy-server',
      '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
      '--remote-debugging-address=127.0.0.1', '--remote-debugging-port=0',
      `--user-data-dir=${profile}`, ...(sandboxOverride ? ['--no-sandbox'] : []),
      'about:blank',
    ], {detached: true, env: {...process.env, TMPDIR: ipcDir}, stdio: ['ignore', 'ignore', 'pipe']});
    let stderr = '';
    chrome.stderr.setEncoding('utf8').on('data', (chunk) => { stderr = (stderr + chunk).slice(0, 3000); });
    chrome.once('error', (error) => controller.abort(error));
    exited = new Promise((resolve) => chrome.once('close', resolve));
    const [port, path] = await until('Chrome DevToolsActivePort', async () => {
      if (chrome.exitCode !== null || chrome.signalCode !== null) {
        throw new Error(`Chrome exited before debugging was ready: ${stderr}`);
      }
      try {
        const [port, path] = (await readFile(join(profile, 'DevToolsActivePort'), 'utf8')).trim().split('\n');
        if (!path) return null; // Wait for the browser to finish writing the file.
        assert.match(port, /^[1-9]\d{0,4}$/);
        assert.ok(Number(port) <= 65535);
        assert.match(path, /^\/devtools\/browser\/[0-9a-f-]+$/);
        return [port, path];
      } catch (error) {
        if (error.code !== 'ENOENT') throw error;
        return null;
      }
    }, signal);
    const debugOrigin = `http://127.0.0.1:${port}`;
    const endpoint = `ws://127.0.0.1:${port}${path}`;
    const response = await fetch(`${debugOrigin}/json/version`, {
      redirect: 'error', signal: AbortSignal.any([signal, AbortSignal.timeout(5_000)]),
    });
    assert.ok(response.ok, `Chrome version endpoint returned ${response.status}`);
    const version = await response.json();
    assert.equal(version.webSocketDebuggerUrl, endpoint, 'Use only the socket from the private profile');
    assert.match(version.Browser, /^(?:HeadlessChrome|Chrome)\/\d+\./);
    console.log(`Benchmark browser: ${version.Browser}`);

    let download;
    let fixtureServed = false;
    let frameId;
    const cdp = connect(endpoint, signal, ({method, params, sessionId}) => {
      if (method === 'Fetch.requestPaused' && sessionId === session) {
        const {requestId, request} = params;
        const requested = new URL(request.url);
        const reply = request.url === historyUrl && request.method === 'GET'
          ? tab('Fetch.fulfillRequest', {
            requestId, responseCode: 200,
            responseHeaders: [{name: 'Content-Type', value: 'application/json'}],
            body: Buffer.from(JSON.stringify(history)).toString('base64'),
          }).then(() => { fixtureServed = true; })
          : requested.origin === url.origin && requested.pathname !== new URL(historyUrl).pathname
            ? tab('Fetch.continueRequest', {requestId})
            : tab('Fetch.failRequest', {requestId, errorReason: 'BlockedByClient'});
        reply.catch((error) => controller.abort(error));
      } else if (download && method === 'Browser.downloadWillBegin') {
        download.started = params;
      } else if (download && method === 'Browser.downloadProgress' && params.guid === download.started?.guid) {
        download.state = params.state;
      }
    });
    socket = cdp.socket;
    await until('CDP socket connection', () => {
      assert.ok(socket.readyState < WebSocket.CLOSING, 'Chrome rejected the CDP socket');
      return socket.readyState === WebSocket.OPEN;
    }, signal);
    const {targetId} = await cdp.command('Target.createTarget', {url: 'about:blank'});
    const {sessionId: session} = await cdp.command('Target.attachToTarget', {targetId, flatten: true});
    const tab = (method, params) => cdp.command(method, params, session);
    await tab('Emulation.setDeviceMetricsOverride', {width: 1440, height: 1000, deviceScaleFactor: 1, mobile: false});
    await tab('Fetch.enable', {patterns: [{urlPattern: '*'}]});
    await cdp.command('Browser.setDownloadBehavior', {behavior: 'allowAndName', downloadPath: downloads, eventsEnabled: true});
    const navigation = await tab('Page.navigate', {url: url.href});
    assert.ok(!navigation.errorText, navigation.errorText);
    frameId = navigation.frameId;

    // Only fixed function bodies are evaluated; all arguments are JSON values.
    const dom = async (fn, ...args) => {
      const {result, exceptionDetails} = await tab('Runtime.evaluate', {
        expression: `(${fn})(${args.map((value) => JSON.stringify(value)).join(',')})`, returnByValue: true,
      });
      assert.ok(!exceptionDetails, exceptionDetails?.exception?.description || exceptionDetails?.text);
      return result.value;
    };
    async function click(scope, heading, name) {
      const point = await dom((scope, heading, name) => {
        const container = document.querySelector(scope);
        const parent = heading ? [...container.querySelectorAll('article')].find(
          (card) => card.querySelector('h3, h4')?.textContent.trim() === heading) : container;
        const button = [...parent.querySelectorAll('button')].find((item) => item.textContent.trim() === name);
        if (!button || button.disabled) return null;
        button.scrollIntoView({block: 'center', behavior: 'instant'});
        const rect = button.getBoundingClientRect();
        const x = rect.x + rect.width / 2;
        const y = rect.y + rect.height / 2;
        return button.contains(document.elementFromPoint(x, y)) ? {x, y} : null;
      }, scope, heading, name);
      assert.ok(point, `Enabled and unobstructed button not found: ${name}`);
      await tab('Input.dispatchMouseEvent', {type: 'mousePressed', ...point, button: 'left', clickCount: 1});
      await tab('Input.dispatchMouseEvent', {type: 'mouseReleased', ...point, button: 'left', clickCount: 1});
    }

    const section = '#case-ivshmem-roundtrip';
    const sendHeading = 'Linux 发送';
    const receiveHeading = 'Linux 接收';
    const overview = 'section[aria-label="概览"]';
    function view() {
      return dom((section, overview, headings) => {
        const summary = document.querySelector(overview);
        const group = document.querySelector(section);
        const cards = group && [...group.querySelectorAll('article')];
        if (!summary || !cards) return null;
        return {
          origin: location.origin,
          overview: summary.innerText,
          regressions: [...summary.querySelectorAll('button')].map((item) => item.textContent.trim()),
          cards: headings.map((heading) => {
            const card = cards.find((item) => item.querySelector('h3, h4')?.textContent.trim() === heading);
            if (!card) return null;
            const legend = [...card.querySelectorAll('button')].find((item) => item.textContent.trim() === '256KiB');
            return {
              pressed: legend?.getAttribute('aria-pressed'),
              paths: card.querySelectorAll('svg path').length,
              summary: [...card.querySelectorAll('header span')].filter((item) => !item.children.length)
                .map((item) => item.textContent.trim())
                .filter((text) => /^(退化|持平) \d+$/.test(text)),
            };
          }),
        };
      }, section, overview, [sendHeading, receiveHeading]);
    }
    async function checkCharts(sendShown, receiveShown) {
      const wanted = [sendShown, receiveShown];
      const state = await until(`chart visibility ${wanted.join('/')}`, async () => {
        const state = await view();
        return state && state.cards.every((card, index) => wanted[index] === null
          ? card === null
          : card?.pressed === String(wanted[index]) && card.paths === Number(wanted[index])) && state;
      }, signal);
      assert.equal(state.origin, url.origin);
      return state;
    }
    async function csv(count) {
      download = {};
      try {
        await click('main', null, `导出 CSV（${count}）`);
        const started = await until('CSV download to start', () => download.started, signal);
        assert.equal(started.frameId, frameId);
        assert.equal(new URL(started.url).protocol, 'blob:');
        assert.equal(new URL(started.url).origin, url.origin);
        assert.equal(started.suggestedFilename, 'tgoskits-benchmark-axvisor-2026-01-02.csv');
        assert.match(started.guid, /^[0-9a-f-]+$/);
        await until('CSV download to complete', () => {
          assert.notEqual(download.state, 'canceled');
          return download.state === 'completed';
        }, signal);
        return await readFile(join(downloads, started.guid));
      } finally {
        download = undefined;
      }
    }
    async function comparisons(sendShown, receiveShown) {
      const state = await checkCharts(sendShown, receiveShown);
      return {overview: state.overview, regressions: state.regressions, summaries: state.cards.map((card) => card.summary), csv: await csv(2)};
    }

    const initial = await comparisons(true, true);
    assert.ok(fixtureServed, 'The local fixture must supply the served history');
    assert.match(initial.overview, /综合变化\s+[-−]10(?:\.0+)?%/);
    assert.match(initial.overview, /退化 1/);
    assert.match(initial.overview, /持平 1/);
    assert.deepEqual(initial.regressions.filter((text) => text === send || text === receive), [send]);
    assert.deepEqual(initial.summaries, [['退化 1'], ['持平 1']]);
    const header = '\uFEFF系统,用例,分组,指标,单位,方向,当前值,基线,变化(%),状态';
    const sendRow = `AxVisor,ivshmem-roundtrip,Linux 发送,${send},MiB/s,越高越好,81,100,-19,退化`;
    const receiveRow = `AxVisor,ivshmem-roundtrip,Linux 接收,${receive},MiB/s,越高越好,100,100,0,持平`;
    assert.ok([[sendRow, receiveRow], [receiveRow, sendRow]].some(
      (rows) => initial.csv.equals(Buffer.from([header, ...rows, ''].join('\r\n')))), 'Exact two-row UTF-8 CSV with BOM');

    await click(section, sendHeading, '256KiB');
    assert.deepEqual(await comparisons(false, true), initial, 'hide the regressed series');
    await click(section, sendHeading, '256KiB');
    assert.deepEqual(await comparisons(true, true), initial, 'restore from the legend');
    await click(section, sendHeading, '256KiB');
    await click(section, receiveHeading, '256KiB');
    assert.deepEqual(await comparisons(false, false), initial, 'hide all series');
    await click(section, null, '显示全部指标');
    assert.deepEqual(await comparisons(true, true), initial, 'restore all series');

    const index = await dom(() => {
      const select = document.querySelector('select[aria-label="指标状态"]');
      select.scrollIntoView({block: 'center', behavior: 'instant'});
      select.focus();
      return [...select.options].findIndex((option) => option.value === 'regressed');
    });
    assert.ok(index > 0, 'Find the regressed option in the actual filter');
    async function key(key, windowsVirtualKeyCode) {
      const params = {key, code: key, windowsVirtualKeyCode};
      await tab('Input.dispatchKeyEvent', {type: 'rawKeyDown', ...params});
      await tab('Input.dispatchKeyEvent', {type: 'keyUp', ...params});
    }
    await key('Home', 36);
    for (let i = 0; i < index; i++) await key('ArrowDown', 40);
    const filtered = await checkCharts(true, null);
    assert.match(filtered.overview, /综合变化\s+[-−]19(?:\.0+)?%/);
    assert.match(filtered.overview, /退化 1/);
    assert.doesNotMatch(filtered.overview, /持平 1/);
    assert.deepEqual(await csv(1), Buffer.from(`${header}\r\n${sendRow}\r\n`));
  } finally {
    try {
      socket?.close();
      if (chrome?.pid) {
        if (chrome.exitCode === null && chrome.signalCode === null) chrome.kill('SIGTERM');
        if (!(await Promise.race([exited.then(() => true), delay(1500, false, {ref: false})]))) {
          try { process.kill(-chrome.pid, 'SIGKILL'); } catch (error) {
            if (error.code !== 'ESRCH') throw error;
          }
          assert.ok(await Promise.race([exited.then(() => true), delay(1500, false)]), 'Chrome did not exit');
        }
      }
    } finally {
      await Promise.all([root, ipcDir].filter(Boolean).map(
        (path) => rm(path, {recursive: true, force: true, maxRetries: 3})));
      process.removeListener('SIGINT', interrupted);
      process.removeListener('SIGTERM', interrupted);
    }
  }
});
