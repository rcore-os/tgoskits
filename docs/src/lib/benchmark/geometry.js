/**
 * Geometry helpers shared by the trend chart and the sparkline.
 * Values are arrays aligned with the builds on the x-axis; a missing value is
 * `null` and breaks the line instead of being drawn as zero.
 */

export const isFiniteNumber = (value) =>
  typeof value === 'number' && Number.isFinite(value);

/** SVG path through the finite values, with gaps where values are missing. */
export function linePath(values, xAt, yAt) {
  let path = '';
  let open = false;
  values.forEach((value, index) => {
    if (!isFiniteNumber(value)) {
      open = false;
      return;
    }
    path += `${open ? 'L' : 'M'}${xAt(index).toFixed(1)} ${yAt(value).toFixed(1)}`;
    open = true;
  });
  return path;
}

/** Closed SVG area between `lower` and `upper` over each run of finite values. */
export function bandPath(lower, upper, xAt, yAt) {
  let path = '';
  let segment = [];
  const flush = () => {
    if (segment.length === 0) return;
    const top = segment.map(([index, , high]) => `${xAt(index).toFixed(1)} ${yAt(high).toFixed(1)}`);
    const bottom = [...segment]
      .reverse()
      .map(([index, low]) => `${xAt(index).toFixed(1)} ${yAt(low).toFixed(1)}`);
    path += `M${top.join('L')}L${bottom.join('L')}Z`;
    segment = [];
  };
  lower.forEach((low, index) => {
    const high = upper[index];
    if (!isFiniteNumber(low) || !isFiniteNumber(high)) {
      flush();
      return;
    }
    segment.push([index, low, high]);
  });
  flush();
  return path;
}

/** Stable, URL-safe anchor for one chart group. */
export function chartAnchor(groupId) {
  return `chart-${groupId.replace(/[^a-zA-Z0-9]+/g, '-')}`;
}
