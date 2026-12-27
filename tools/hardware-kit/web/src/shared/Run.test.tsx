// @vitest-environment jsdom
import { it, expect, vi } from "vitest";
import { render, fireEvent, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { Start } from "./Run";
import { phase, type Run } from "./data";
const { mutate, runs, jobs } = vi.hoisted(() => ({
  mutate: vi.fn(),
  runs: [] as Run[],
  jobs: [] as {
    job: { id: string; phase: string };
    project: { experiment: string };
  }[],
}));
vi.mock("./data", async (original) => ({
  ...(await original<typeof import("./data")>()),
  useJobs: () => ({ data: jobs }),
  useRuns: () => ({ data: runs }),
  useLaunch: () => ({ mutate }),
}));

it("keeps a prepared experiment idle until requested and exposes its active managed run", () => {
  const item = (
    <MemoryRouter>
      <Start experiment={{ name: "demo", os: "starry", kind: "qemu" }} />
    </MemoryRouter>
  );
  const view = render(item);
  expect(mutate).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "运行" }));
  expect(mutate).toHaveBeenCalledWith({ action: "run", name: "demo" });
  runs.push({
    id: "existing",
    args: ["experiment", "run", "demo"],
    active: true,
    managed: true,
    source: "agent",
    started: 10,
    uri: "",
  });
  view.rerender(
    <MemoryRouter>
      <Start experiment={{ name: "demo", os: "starry", kind: "qemu" }} />
    </MemoryRouter>,
  );
  expect(screen.getByRole("link").getAttribute("href")).toBe(
    "/console/existing",
  );
  expect(screen.getByRole("button", { name: "停止" })).toBeTruthy();
  expect(phase({ ...runs[0], active: false })).toBe("已中断");
  expect(
    phase({ ...runs[0], ended: 12, active: false, exit: 0, job: "guest" }),
  ).toBe("已提交");
  runs[0].active = false;
  jobs.push({
    job: { id: "guest", phase: "running" },
    project: { experiment: "demo" },
  });
  view.rerender(
    <MemoryRouter>
      <Start
        experiment={{
          name: "demo",
          os: "starry",
          kind: "qemu",
          preset: "ubuntu-desktop",
        }}
      />
    </MemoryRouter>,
  );
  expect(screen.getByRole("link").getAttribute("href")).toBe("/console/guest");
  expect(screen.getByRole("button", { name: "停止" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "运行" })).toBeNull();
});
