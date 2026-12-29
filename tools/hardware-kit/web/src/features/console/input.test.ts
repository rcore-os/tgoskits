import { expect, it } from "vitest";
import { coordinates, keyName } from "./input";
it("maps resized pointer coordinates to guest pixels and clamps captured releases", () => {
  const rect = { left: 32, top: 48, width: 512, height: 384 } as DOMRect,
    frame = { width: 1024, height: 768 };
  expect(coordinates({ clientX: 288, clientY: 240 }, rect, frame)).toEqual({
    x: 512,
    y: 384,
  });
  expect(coordinates({ clientX: -10, clientY: 480 }, rect, frame)).toEqual({
    x: 0,
    y: 767,
  });
  expect(keyName("Digit0")).toBe("0");
  expect(keyName("KeyT")).toBe("t");
  expect(keyName("MetaLeft")).toBeUndefined();
});
