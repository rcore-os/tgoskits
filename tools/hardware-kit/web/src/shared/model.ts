export type Step = {
  id: string;
  title: string;
  needs: string[];
  stage?: string;
  status: string;
  message: string;
  acceptance: string;
};
export type Plan = {
  plan_id: string;
  goal: string;
  revision: number;
  steps: Step[];
  stages?: { id: string; title: string }[];
  target: { identity: string; preset: string };
};
export type Job = {
  size?: [number, number];
  streams?: { rfb: boolean; rtc: boolean; input: boolean };
  job: { id: string; phase: string; bytes: number; log_truncated: boolean };
  project: { started: number; run_id: string; experiment?: string };
  ready: boolean;
  sequence: number;
  generation: number;
  controlled: boolean;
  intervened: boolean;
};
export type State = {
  workspace: string;
  name: string;
  branch: string;
  instances: { name: string; id: string; port: number }[];
  plans: Plan[];
  events: {
    seq: number;
    ts: number;
    plan: string;
    node: string | null;
    kind: string;
    message: string;
  }[];
  files: {
    id: number;
    plan: string;
    node: string;
    name: string;
    size: number;
    digest: string;
  }[];
  links: { plan: string; node: string; job: string | null; run: string }[];
};
export const status: Record<string, string> = {
  evidence: "归档",
  pending: "待开始",
  running: "进行中",
  waiting: "待反馈",
  blocked: "受阻",
  verifying: "验证中",
  completed: "已完成",
  failed: "失败",
  skipped: "已跳过",
  superseded: "已替换",
  create: "新计划",
  apply: "调整流程",
  attach: "关联运行",
};
export async function api(path: string, body?: unknown, signal?: AbortSignal) {
  const r = await fetch("/api/" + path, {
    method: body === undefined ? "GET" : "POST",
    headers: { Authorization: "Bearer " + sessionStorage.studio },
    body: body === undefined ? undefined : JSON.stringify(body),
    signal,
    keepalive: body !== undefined && path !== "workbench",
  });
  if (r.status === 401) {
    sessionStorage.removeItem("studio");
    window.dispatchEvent(new Event("unpaired"));
  }
  if (!r.ok) throw Error("请求未完成 · " + r.status);
  return r;
}
export function download(name: string, data: Blob) {
  const a = document.createElement("a");
  a.href = URL.createObjectURL(data);
  a.download = name;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 2000);
}
