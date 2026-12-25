import { useEffect } from "react";
import { useQuery, useQueryClient, useMutation } from "@tanstack/react-query";
import { useNavigate } from "react-router-dom";
import { api, type State, type Job } from "./model";

export type Run = {
  job?: string;
  display?: boolean;
  id: string;
  started: number;
  ended?: number;
  active?: boolean;
  managed?: boolean;
  exit?: number;
  canceled?: boolean;
  args: string[];
  source: string;
  reference?: string;
  commit?: string;
  uri: string;
};
export type Log = Run & {
  log: string;
  offset: number;
  console?: boolean;
  config?: Record<string, string>;
  repeatable: boolean;
  events: Record<string, unknown>[];
};
export type Experiment = {
  name: string;
  os: string;
  kind: string;
  preset?: string;
  interactive?: boolean;
  app?: string;
  arch?: string;
  error?: string;
};

export function describeExperiment(x: Experiment) {
  const label = [x.app ?? x.preset, x.arch].filter(Boolean).join(" ");
  if (x.os !== "starry" || x.kind !== "qemu") return label;
  return label + (x.interactive ? " · 交互体验" : " · 自动测试");
}

export async function call<T>(
  action: string,
  params: object = {},
  signal?: AbortSignal,
): Promise<T> {
  const data = await (
    await api("workbench", { ...params, action }, signal)
  ).json();
  if (data.error) throw Error(data.error);
  return data;
}

export function useStudio() {
  const client = useQueryClient();
  const state = useQuery({
    queryKey: ["state"],
    queryFn: async ({ signal }): Promise<State> =>
      (await api("state", undefined, signal)).json(),
    refetchInterval: 15000,
  });
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    async function events() {
      while (!signal.aborted) {
        try {
          const stream = (
            await api("events", undefined, signal)
          ).body!.getReader();
          while (!signal.aborted) {
            const { done } = await stream.read();
            if (done) break;
            await client.invalidateQueries({ queryKey: ["state"] });
          }
        } catch {
          if (signal.aborted) return;
        }
        await new Promise((resolve) => setTimeout(resolve, 2000));
      }
    }
    events();
    return () => controller.abort();
  }, [client]);
  return state;
}

export function useRuns() {
  return useQuery({
    queryKey: ["runs"],
    queryFn: ({ signal }) => call<Run[]>("runs", {}, signal),
    refetchInterval: (q) => (q.state.data?.some((r) => r.active) ? 1200 : 3000),
  });
}
export function useExperiments() {
  return useQuery({
    queryKey: ["list"],
    queryFn: ({ signal }) => call<Experiment[]>("list", {}, signal),
    refetchInterval: 4000,
  });
}
export function useJobs(enabled = true) {
  return useQuery({
    queryKey: ["jobs"],
    enabled,
    retry: false,
    queryFn: async ({ signal }) => {
      const { items }: { items: Job[] } = await (
        await api("jobs", undefined, signal)
      ).json();
      return items.sort((a, b) => b.project.started - a.project.started);
    },
    refetchInterval: (q) =>
      q.state.data?.some((j) => j.job.phase === "running" && !j.streams)
        ? 500
        : q.state.data?.some((j) => j.job.phase === "running")
          ? 1500
          : 6000,
  });
}
export function useLaunch() {
  const navigate = useNavigate(),
    client = useQueryClient();
  return useMutation({
    mutationFn: ({
      action,
      ...params
    }: {
      action: string;
      [k: string]: unknown;
    }) => call<{ id?: string }>(action, params),
    onSuccess: (r) => {
      client.invalidateQueries({ queryKey: ["runs"] });
      client.invalidateQueries({ queryKey: ["list"] });
      if (r.id) navigate("/console/" + r.id);
    },
  });
}

export const title = (run: Run) =>
  run.args[0] === "experiment"
    ? run.args[2]
    : run.args[1] === "app" && run.args.includes("-t")
      ? [run.args[0], run.args[run.args.indexOf("-t") + 1]].join(" · ")
      : run.args.join(" ");
export const phase = (r: Run) =>
  r.active
    ? "运行中"
    : r.canceled
      ? "已停止"
      : !r.ended
        ? "已中断"
        : r.exit === 0
          ? r.job
            ? "已提交"
            : "已通过"
          : "失败";
export const time = (ts: number) =>
  new Date(ts * 1000).toLocaleString("zh-CN", {
    month: "numeric",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  });
