// Run against a local Docusaurus preview (dev or served build):
// BENCHMARK_URL=http://localhost:3000/tgoskits/benchmark \
// BENCHMARK_PLAYWRIGHT=/path/to/playwright-core \
// BENCHMARK_CHROMIUM=/path/to/chromium \
// node --test tests/benchmark-legend.browser.test.cjs
// BENCHMARK_CHROMIUM is optional if Playwright's bundled Chromium is available.
const assert = require('node:assert/strict');
const {buffer} = require('node:stream/consumers');
const test = require('node:test');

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

test('hiding source chart series does not filter comparisons or the CSV download', async (t) => {
  const {BENCHMARK_URL, BENCHMARK_PLAYWRIGHT, BENCHMARK_CHROMIUM} = process.env;
  assert.ok(BENCHMARK_URL && BENCHMARK_PLAYWRIGHT, 'Set BENCHMARK_URL and BENCHMARK_PLAYWRIGHT (see file header)');
  const {chromium} = require(BENCHMARK_PLAYWRIGHT);
  const browser = await chromium.launch({executablePath: BENCHMARK_CHROMIUM});
  t.after(() => browser.close());
  const page = await browser.newPage({viewport: {width: 1440, height: 1000}});
  page.setDefaultTimeout(10_000);
  await page.route('**/benchmark/history.json', (route) => route.fulfill({json: history}));

  const url = new URL(BENCHMARK_URL);
  url.search = new URLSearchParams({source: 'axvisor', cases: 'ivshmem-roundtrip'});
  await page.goto(url.href);

  const overview = page.getByRole('region', {name: '概览'});
  const regressions = overview.getByRole('button', {name: send, exact: true});
  const section = page.locator('#case-ivshmem-roundtrip');
  const cardFor = (name) =>
    section.getByRole('article').filter({has: page.getByRole('heading', {name, exact: true})});
  const sendCard = cardFor('Linux 发送');
  const receiveCard = cardFor('Linux 接收');
  const legendFor = (card) => card.getByRole('button', {name: '256KiB', exact: true});

  async function checkChart(card, shown) {
    const legend = legendFor(card);
    assert.equal(await legend.getAttribute('aria-pressed'), String(shown));
    assert.equal(await card.locator('svg path').count(), Number(shown), 'drawn series path count');
  }

  async function download(count) {
    const button = page.getByRole('button', {name: `导出 CSV（${count}）`, exact: true});
    assert.equal(await button.isEnabled(), true, 'filtered metrics should remain exportable');
    const [file] = await Promise.all([page.waitForEvent('download'), button.click()]);
    assert.equal(file.suggestedFilename(), 'tgoskits-benchmark-axvisor-2026-01-02.csv');
    return buffer(await file.createReadStream());
  }

  async function comparisons() {
    return {
      overview: await overview.innerText(),
      regressionItems: await regressions.allTextContents(),
      sendSummary: await sendCard.getByText('退化 1', {exact: true}).innerText(),
      receiveSummary: await receiveCard.getByText('持平 1', {exact: true}).innerText(),
      csv: await download(2),
    };
  }

  await checkChart(sendCard, true);
  await checkChart(receiveCard, true);
  const initial = await comparisons();
  assert.match(initial.overview, /综合变化\s+[-−]10(?:\.0+)?%/);
  assert.match(initial.overview, /退化 1/);
  assert.match(initial.overview, /持平 1/);
  assert.deepEqual(initial.regressionItems, [send]);
  const [header, ...rows] = initial.csv.toString().trimEnd().split('\r\n');
  const sendRow = `AxVisor,ivshmem-roundtrip,Linux 发送,${send},MiB/s,越高越好,81,100,-19,退化`;
  const receiveRow = `AxVisor,ivshmem-roundtrip,Linux 接收,${receive},MiB/s,越高越好,100,100,0,持平`;
  assert.equal(header, '\uFEFF系统,用例,分组,指标,单位,方向,当前值,基线,变化(%),状态');
  assert.deepEqual(rows.sort(), [sendRow, receiveRow].sort());

  await legendFor(sendCard).click();
  await checkChart(sendCard, false);
  await checkChart(receiveCard, true);
  assert.deepEqual(await comparisons(), initial, 'hide the regressed series');

  await legendFor(sendCard).click();
  await checkChart(sendCard, true);
  assert.deepEqual(await comparisons(), initial, 'restore from the legend');

  await legendFor(sendCard).click();
  await legendFor(receiveCard).click();
  await checkChart(sendCard, false);
  await checkChart(receiveCard, false);
  assert.deepEqual(await comparisons(), initial, 'hide all series');

  await section.getByRole('button', {name: '显示全部指标'}).click();
  await checkChart(sendCard, true);
  await checkChart(receiveCard, true);
  assert.deepEqual(await comparisons(), initial, 'restore all series');

  await page.getByRole('combobox', {name: '指标状态'}).selectOption('regressed');
  assert.match(await overview.innerText(), /综合变化\s+[-−]19(?:\.0+)?%/);
  assert.doesNotMatch(await overview.innerText(), /持平 1/);
  assert.equal(await receiveCard.count(), 0);
  assert.deepEqual(await download(1), Buffer.from(`${header}\r\n${sendRow}\r\n`));
});
