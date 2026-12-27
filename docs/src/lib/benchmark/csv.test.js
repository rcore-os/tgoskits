import test from 'node:test';
import assert from 'node:assert/strict';

import {comparisonCsv} from './csv.js';

test('comparisonCsv writes a header and one line per row', () => {
  const csv = comparisonCsv([
    {
      source: 'StarryOS',
      case: 'sysbench',
      group: 'sysbench',
      metric: 'sysbench/cpu-1',
      unit: 'events/s',
      direction: '越高越好',
      current: 251.16,
      baseline: 248.5,
      deltaPercent: 1.07,
      status: '持平',
    },
  ]);
  assert.equal(
    csv,
    '系统,用例,分组,指标,单位,方向,当前值,基线,变化(%),状态\r\n' +
      'StarryOS,sysbench,sysbench,sysbench/cpu-1,events/s,越高越好,251.16,248.5,1.07,持平\r\n',
  );
});

test('comparisonCsv quotes cells that contain separators or quotes', () => {
  const csv = comparisonCsv([
    {
      source: 'AxVisor',
      case: 'a,b',
      group: 'say "hi"',
      metric: 'line\nbreak',
      unit: 'ns',
      direction: '越低越好',
      current: null,
      baseline: undefined,
      deltaPercent: null,
      status: '缺失',
    },
  ]);
  const [, row] = csv.trimEnd().split('\r\n');
  assert.equal(row, 'AxVisor,"a,b","say ""hi""","line\nbreak",ns,越低越好,,,,缺失');
});

test('comparisonCsv of no rows is just the header', () => {
  assert.equal(comparisonCsv([]), '系统,用例,分组,指标,单位,方向,当前值,基线,变化(%),状态\r\n');
});
