// @vitest-environment jsdom
import { expect, it, vi } from "vitest";
import { openControl } from "./streams";

it("reports a denied claim and loses an expired lease exactly once", async () => {
  let socket: FakeSocket;
  class FakeSocket {
    onmessage?: (event: { data: string }) => void;
    onclose?: () => void;
    constructor() {
      socket = this;
    }
    reply(value: object) {
      this.onmessage?.({ data: JSON.stringify(value) });
    }
    close() {
      this.onclose?.();
    }
  }
  vi.stubGlobal("WebSocket", FakeSocket);
  try {
    const lost = vi.fn();
    const pending = openControl("example", lost);
    socket!.reply({ error: "control_busy", status: 409 });
    await expect(pending).rejects.toThrow("其他人正在控制");
    expect(lost).not.toHaveBeenCalled();

    const next = openControl("example", lost);
    socket!.reply({ token: "owned", lease_ms: 5000 });
    await expect(next).resolves.toMatchObject({ token: "owned" });
    socket!.reply({ error: "control_lost", status: 409 });
    socket!.close();
    expect(lost).toHaveBeenCalledExactlyOnceWith("控制权已过期，请重新接管");
  } finally {
    vi.unstubAllGlobals();
  }
});
