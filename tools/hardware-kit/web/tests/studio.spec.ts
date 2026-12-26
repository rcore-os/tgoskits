import { test, expect } from "@playwright/test";
import { execFileSync, spawn } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  writeFileSync,
  rmSync,
} from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { randomUUID } from "node:crypto";

test("pair once, navigate freely, share one guest and recover without Cargo", async ({
  page,
  context,
}) => {
  const cwd = mkdtempSync(tmpdir() + "/tg-ui-");
  const env = {
    ...process.env,
    XDG_STATE_HOME: cwd + "/state",
    OSTOOL_SERVICE_DIR: cwd + "/devices",
  };
  const binary =
    process.env.TG_STUDIO_BIN ?? resolve("../../../target/debug/tg-studio");
  const call = (...args: string[]) =>
    execFileSync(binary, args, { env, cwd, encoding: "utf8" }).trim();
  const socket = cwd + "/serial";
  let guest = "",
    errors: string[] = [];
  const bridge = createServer((s) => {
    s.write("booted\r\n");
    s.on("data", (chunk) => {
      guest += chunk.toString();
      s.write(chunk);
    });
  });
  await new Promise<void>((resolve) => bridge.listen(socket, resolve));
  mkdirSync(cwd + "/tools/hardware-kit", { recursive: true });
  writeFileSync(cwd + "/Cargo.toml", "broken manifest [");
  page.on("pageerror", (e) => errors.push(e.message));
  try {
    const instance = JSON.parse(call("studio", "start", "--json"));
    rmSync(cwd + "/tools/hardware-kit", { recursive: true });
    expect(JSON.parse(call("studio", "status", "--json")).id).toBe(instance.id);
    const id = randomUUID(),
      dir = cwd + "/.tgos/runs/" + id;
    mkdirSync(dir, { recursive: true });
    const proc = readFileSync("/proc/self/stat", "utf8")
      .split(") ")[1]
      .split(" ");
    writeFileSync(
      dir + "/run.json",
      JSON.stringify({
        id,
        workspace: instance.id,
        pid: process.pid,
        start: proc[19],
        source: "agent",
        args: ["starry", "board"],
        started: Math.floor(Date.now() / 1000),
      }),
    );
    writeFileSync(dir + "/output.log", "boot");
    const first = call("studio", "ticket"),
      second = call("studio", "ticket");
    await page.goto(first);
    await expect(page.getByRole("heading", { name: "总览" })).toBeVisible();
    expect(page.url()).toBe(instance.url);
    const origin = instance.url.slice(0, -1);
    const replay = await context.request.post(origin + "/api/pair", {
      data: first.split("#pair=")[1],
      headers: { Origin: origin },
    });
    expect(replay.status()).toBe(401);
    await page.locator('nav a[href="/experiments"]').click();
    await page.reload();
    await expect(page.getByRole("heading", { name: "实验" })).toBeVisible();
    await page.goBack();
    await page
      .locator('a[href="/console/' + id + '"]')
      .first()
      .click();
    await expect(page.getByText("只读")).toBeVisible();
    await expect(page.getByRole("button", { name: "显示器" })).toHaveCount(0);
    call("hardware", "uart", "--run", id, "--socket", socket);
    await expect(page.getByText("旁观")).toBeVisible();
    call("hardware", "input", "--run", id, "--text", "agent");
    await expect.poll(() => guest).toContain("agent");
    await expect(page.getByText("Agent 控制中")).toBeVisible();
    const other = await context.newPage();
    await other.goto(second.replace("/#", "/console/" + id + "#"));
    await expect(other.getByText("Agent 控制中")).toBeVisible();
    await page.bringToFront();
    await page.getByText("接管输入").click();
    await expect(page.getByText("正在控制")).toBeVisible();
    await expect(other.getByText("他人控制中")).toBeVisible();
    await page.keyboard.type("hello");
    await expect.poll(() => guest).toContain("hello");
    expect(() =>
      call("hardware", "input", "--run", id, "--text", "blocked"),
    ).toThrow();
    await page.getByText("交还控制").click();
    await expect(other.getByText("旁观")).toBeVisible();
    await other.close();
    const video = spawn(
      binary,
      ["hardware", "video", "--run", id, "--source", "-"],
      { env, cwd },
    );
    const feed = spawn("ffmpeg", [
      "-loglevel",
      "error",
      "-re",
      "-f",
      "lavfi",
      "-i",
      "testsrc=size=320x200:rate=8",
      "-threads",
      "1",
      "-f",
      "mjpeg",
      "pipe:1",
    ]);
    feed.stdout.pipe(video.stdin);
    video.stdin.on("error", () => {});
    try {
      const display = page.getByRole("button", { name: "显示器" });
      await expect(display).toHaveAttribute("aria-pressed", "true", {
        timeout: 12000,
      });
      await expect(page.locator("#screen canvas")).toHaveJSProperty(
        "width",
        320,
      );
      await expect(page.locator(".terminal-host")).toBeHidden();
      await page.getByRole("button", { name: "展开副视图" }).click();
      await expect(page.locator(".terminal-host")).toBeVisible();
      await page.getByRole("button", { name: "Shell" }).click();
      await page.getByRole("button", { name: "全屏", exact: true }).click();
      await expect
        .poll(() => page.evaluate(() => !!document.fullscreenElement))
        .toBe(true);
      await page.evaluate(() => document.exitFullscreen());
      await page.getByRole("button", { name: "展开副视图" }).click();
      await expect(page.locator("#screen")).toBeHidden();
      await page.emulateMedia({ colorScheme: "dark" });
      await page.setViewportSize({ width: 390, height: 844 });
      await page.getByRole("button", { name: "导航" }).click();
      await page.locator('nav a[href="/"]').click();
      await expect(page.getByRole("heading", { name: "总览" })).toBeVisible();
      expect(errors).toEqual([]);
    } finally {
      feed.kill();
      video.stdin.end();
    }
  } finally {
    try {
      mkdirSync(cwd + "/tools/hardware-kit", { recursive: true });
      call("studio", "stop");
    } finally {
      bridge.close();
      rmSync(cwd, { recursive: true, force: true });
    }
  }
});
