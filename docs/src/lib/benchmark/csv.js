/** CSV export of the comparison rows the page currently shows. */

const COLUMNS = [
  ['source', '系统'],
  ['case', '用例'],
  ['group', '分组'],
  ['metric', '指标'],
  ['unit', '单位'],
  ['direction', '方向'],
  ['current', '当前值'],
  ['baseline', '基线'],
  ['deltaPercent', '变化(%)'],
  ['status', '状态'],
];

function escapeCell(value) {
  if (value === null || value === undefined) return '';
  const text = String(value);
  return /[",\r\n]/.test(text) ? `"${text.replaceAll('"', '""')}"` : text;
}

/**
 * Build the CSV text for `rows`. Numbers are written as stored, the change
 * as a percentage number, so the file can be sorted and charted elsewhere.
 */
export function comparisonCsv(rows) {
  const lines = [COLUMNS.map(([, title]) => escapeCell(title)).join(',')];
  for (const row of rows) {
    lines.push(COLUMNS.map(([key]) => escapeCell(row[key])).join(','));
  }
  return `${lines.join('\r\n')}\r\n`;
}
