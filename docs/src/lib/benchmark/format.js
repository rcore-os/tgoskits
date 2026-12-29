/** Number, unit and axis formatting for the benchmark page. */

const isFiniteNumber = (value) => typeof value === 'number' && Number.isFinite(value);

const formatters = new Map();
const microseconds = new Intl.NumberFormat('en-US', {
  minimumFractionDigits: 3,
  maximumFractionDigits: 3,
});

function formatter(digits) {
  if (!formatters.has(digits)) {
    formatters.set(
      digits,
      new Intl.NumberFormat('en-US', {maximumFractionDigits: digits}),
    );
  }
  return formatters.get(digits);
}

/** Full value with thousands separators, keeping up to `digits` decimals. */
export function formatNumber(value, digits = 2) {
  if (!isFiniteNumber(value)) return '—';
  return formatter(digits).format(value);
}

/** A metric value in its unit; a speed-up ratio is shown as a multiplier. */
export function formatValue(value, unit) {
  if (!isFiniteNumber(value)) return '—';
  if (unit === '×') return `${formatNumber(value, 3)}×`;
  if (unit === 'μs') return microseconds.format(value);
  return formatNumber(value);
}

/** Compact axis label: 950, 1.7k, 1.55M. */
export function formatTick(value, unit) {
  if (!isFiniteNumber(value)) return '';
  if (unit === 'μs') return formatValue(value, unit);
  const absolute = Math.abs(value);
  if (absolute >= 1e9) return `${trim(value / 1e9)}G`;
  if (absolute >= 1e6) return `${trim(value / 1e6)}M`;
  if (absolute >= 1e3) return `${trim(value / 1e3)}k`;
  return trim(value);
}

function trim(value) {
  return String(Number(value.toFixed(2)));
}

/** Signed relative change, for example `+1.2%` or `−3.4%`. */
export function formatPercent(ratio, digits = 1) {
  if (!isFiniteNumber(ratio)) return '—';
  const percent = ratio * 100;
  const rounded = Number(percent.toFixed(digits));
  if (rounded === 0) return '0%';
  const sign = rounded > 0 ? '+' : '−';
  return `${sign}${Math.abs(rounded).toFixed(digits)}%`;
}

export function formatUnit(unit) {
  return unit === '×' ? '加速比（倍）' : unit;
}

export function directionHint(direction) {
  if (direction === 'higher') return '↑ 越高越好';
  if (direction === 'lower') return '↓ 越低越好';
  return '';
}

/**
 * Round a data range out to readable tick values.
 * Returns the domain plus every tick, so callers can scale and label.
 */
export function niceScale(min, max, target = 5) {
  if (!isFiniteNumber(min) || !isFiniteNumber(max)) return {min: 0, max: 1, ticks: [0, 1]};
  let low = Math.min(min, max);
  let high = Math.max(min, max);
  if (low === high) {
    const pad = Math.abs(low) * 0.01 || 1;
    low -= pad;
    high += pad;
  }
  const rawStep = (high - low) / Math.max(1, target - 1);
  const magnitude = 10 ** Math.floor(Math.log10(rawStep));
  // Drop float noise so a ratio of exactly 5 does not jump to the next step.
  const residual = Number((rawStep / magnitude).toPrecision(12));
  const nice = residual <= 1 ? 1 : residual <= 2 ? 2 : residual <= 2.5 ? 2.5 : residual <= 5 ? 5 : 10;
  const step = nice * magnitude;
  // A value that sits exactly on a tick must not be pushed to the next one by
  // floating point noise, so the bounds are snapped with a relative epsilon.
  const first = Math.floor(low / step + epsilon(low / step));
  const last = Math.ceil(high / step - epsilon(high / step));
  const ticks = [];
  for (let index = first; index <= last; index += 1) {
    ticks.push(Number((index * step).toFixed(10)));
  }
  return {min: ticks[0], max: ticks[ticks.length - 1], step, ticks};
}

function epsilon(quotient) {
  return 1e-9 * Math.max(1, Math.abs(quotient));
}
