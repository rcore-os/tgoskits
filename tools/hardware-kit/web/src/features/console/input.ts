const keys: Record<string, string> = {
  AltLeft: "alt",
  ArrowUp: "up",
  ArrowDown: "down",
  ArrowLeft: "left",
  ArrowRight: "right",
  Slash: "slash",
  Enter: "ret",
  Backspace: "backspace",
  ShiftLeft: "shift",
  ControlLeft: "ctrl",
  Escape: "esc",
  Space: "spc",
  NumpadMultiply: "kp_multiply",
  NumpadEnter: "kp_enter",
  Tab: "tab",
  Equal: "equal",
  Minus: "minus",
  Period: "dot",
};
export function keyName(code: string) {
  return (
    keys[code] ??
    /^(?:Key([A-Z])|Digit([0-9]))$/
      .exec(code)?.[0]
      .replace(/^(Digit|Key)/, "")
      .toLowerCase()
  );
}

export function coordinates(
  event: { clientX: number; clientY: number },
  rect: DOMRect,
  frame: { width: number; height: number },
) {
  if (!rect.width || !rect.height || !frame.width || !frame.height) return;
  const pixel = (ratio: number, n: number) =>
    Math.max(0, Math.min(n - 1, Math.floor(ratio * n)));
  return {
    x: pixel((event.clientX - rect.left) / rect.width, frame.width),
    y: pixel((event.clientY - rect.top) / rect.height, frame.height),
  };
}
