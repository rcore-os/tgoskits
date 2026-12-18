import { useEffect, useState, lazy, Suspense } from "react";
import { FlaskConical, ListChecks, Terminal } from "lucide-react";
const Workbench = lazy(() => import("./Workbench"));
import { createRoot } from "react-dom/client";
import {
  LayoutDashboard,
  Workflow,
  Monitor,
  Activity,
  FileCheck2,
  GitBranch,
  Layers3,
  ArrowUpRight,
  CircleAlert,
  LoaderCircle,
  CircleCheck,
  ChevronRight,
} from "lucide-react";
import * as Dialog from "@radix-ui/react-dialog";
import { Reports } from "./Evidence";
import { api, status, type State, type Job } from "./model";
import Device from "./Device";
import "./style.css";
const Flow = lazy(() => import("./Flow"));
const pages = [
  "项目总览",
  "流程进展",
  "设备控制",
  "动态记录",
  "验收报告",
  "实验配置",
  "测试用例",
  "运行记录",
];
const icons = [
  LayoutDashboard,
  Workflow,
  Monitor,
  Activity,
  FileCheck2,
  FlaskConical,
  ListChecks,
  Terminal,
];
function App() {
  const [auth, login] = useState(!!sessionStorage.studio),
    [err, error] = useState(""),
    [s, load] = useState<State>(),
    [jobs, setJobs] = useState<Job[]>([]),
    [online, connect] = useState(false),
    [sync, signal] = useState(false);
  const [hasFlow, keepFlow] = useState(false);
  useEffect(() => {
    if (auth) return;
    const pair = new URLSearchParams(location.hash.slice(1)).get("pair");
    if (!pair) return;
    history.replaceState(null, "", `${location.pathname}${location.search}`);
    fetch("/api/pair", { method: "POST", body: pair })
      .then(async (r) => {
        if (!r.ok) throw new Error("pairing failed");
        sessionStorage.studio = await r.json();
        login(true);
      })
      .catch(() => error("链接已过期，请让 Agent 重新生成连接链接"));
  }, [auth]);
  const [page, changePage] = useState(Number(sessionStorage.page) || 0),
    [plan, pick] = useState(sessionStorage.plan || ""),
    [selected, set] = useState<string[]>(
      JSON.parse(sessionStorage.selection || "[]"),
    ),
    [job, target] = useState(""),
    [filter, query] = useState("");
  function go(i: number) {
    changePage(i);

    document.querySelector("article")?.scrollTo(0, 0);
  }
  useEffect(() => {
    sessionStorage.page = page;
    if (page === 1) keepFlow(true);
    sessionStorage.plan = plan;
    sessionStorage.selection = JSON.stringify(selected);
  }, [page, plan, selected]);
  useEffect(() => {
    if (!auth) return;
    const ctl = new AbortController(),
      quit = () => {
        login(false);
        load(undefined);
        setJobs([]);
      };
    window.addEventListener("unpaired", quit);
    async function stream() {
      while (!ctl.signal.aborted)
        try {
          const reader = (
            await api("events", undefined, ctl.signal)
          ).body!.getReader();
          while (!(await reader.read()).done) {
            const next: State = await (
              await api("state", undefined, ctl.signal)
            ).json();
            if (
              sessionStorage.workspace &&
              sessionStorage.workspace !== next.workspace
            ) {
              set([]);
              pick("");
              target("");
              changePage(0);
            }
            sessionStorage.workspace = next.workspace;
            load(next);
            signal(true);
          }
        } catch {
          signal(false);
          await new Promise((r) => setTimeout(r, 1500));
        }
    }
    stream();
    return () => {
      ctl.abort();
      window.removeEventListener("unpaired", quit);
    };
  }, [auth]);
  useEffect(() => {
    if (!auth || !s || !(page === 2 || s.links.length)) return;
    let off = false;
    async function poll() {
      try {
        const data = await (await api("jobs")).json();
        if (!off) {
          setJobs(
            data.items.sort(
              (a: Job, b: Job) => b.project.started - a.project.started,
            ),
          );
          connect(true);
        }
      } catch {
        connect(false);
      }
      if (!off) setTimeout(poll, page === 2 ? 260 : 4000);
    }
    poll();
    return () => {
      off = true;
    };
  }, [auth, page, !!s, !!s?.links.length]);
  if (!auth)
    return (
      <Dialog.Root open>
        <Dialog.Content className="login">
          <Dialog.Title>TGOS Studio</Dialog.Title>
          <Dialog.Description>输入此工作区的一次性配对码</Dialog.Description>
          <form
            onSubmit={async (e) => {
              e.preventDefault();
              const r = await fetch("/api/pair", {
                method: "POST",
                body: String(new FormData(e.currentTarget).get("code")).trim(),
              });
              if (!r.ok) return error("配对码无效或已过期");
              sessionStorage.studio = await r.json();
              error("");
              login(true);
            }}
          >
            <input
              name="code"
              type="password"
              required
              autoComplete="off"
              placeholder="配对码"
            />
            <button className="primary">连接工作区</button>
            {err}
          </form>
        </Dialog.Content>
      </Dialog.Root>
    );
  if (!s) return <p>正在连接工作区…</p>;
  const p = s.plans.find((x) => x.plan_id === plan) || s.plans[0],
    all = s.plans.flatMap((t) =>
      t.steps.map((n) => ({ ...n, plan: t.plan_id })),
    );
  const open = (id: string, n?: string) => {
    pick(id);
    set(n ? [n] : []);
    go(1);
  };
  const device = (id: string) => {
    target(id);
    go(2);
  };
  const active = job
    ? jobs.find((j) => j.job.id === job)
    : (jobs.find((j) => j.job.phase === "running") ?? jobs[0]);
  const events = s.events.filter((e) => {
    const a = all.find((n) => n.id === e.node && n.plan === e.plan);
    return (
      page !== 3 ||
      [
        e.plan,
        e.node,
        e.kind,
        status[e.kind],
        e.message,
        a?.title,
        a?.stage,
        ...s.links
          .filter((l) => l.plan === e.plan && l.node === e.node)
          .map((l) => l.job),
      ]
        .join(" ")
        .includes(filter)
    );
  });
  const focus = all.filter((n) =>
    ["failed", "waiting", "blocked", "verifying", "running"].includes(n.status),
  );
  const attention = focus.filter(
    (n) => !["running", "verifying"].includes(n.status),
  );
  const feed = (
    <div className="feed">
      {events.slice(0, page === 0 ? 6 : undefined).map((e) => (
        <button
          key={e.seq}
          onClick={() =>
            open(
              e.plan,
              all.some((n) => n.id === e.node && n.plan === e.plan)
                ? e.node!
                : undefined,
            )
          }
        >
          <time title={new Date(e.ts * 1000).toLocaleString("zh-CN")}>
            {new Date(e.ts * 1000).toLocaleTimeString("zh-CN", {
              hour12: false,
            })}
          </time>
          <label className={e.kind}>{status[e.kind]}</label>
          <div>
            <b>
              {all.find((n) => n.id === e.node && n.plan === e.plan)?.title ||
                e.plan}
            </b>
            <p>{e.message}</p>
          </div>
        </button>
      ))}
    </div>
  );
  return (
    <div className="app">
      <nav>
        <strong className="row">
          <Layers3 />
          TGOS Studio
        </strong>
        {[0, 5, 6, 7, 2, 1, 3, 4].map((i) => {
          const name = pages[i];
          const Icon = icons[i];
          return (
            <button
              key={name}
              className={page === i ? "active" : ""}
              onClick={() => go(i)}
            >
              <Icon />
              {name}
            </button>
          );
        })}
        <small className="mt-auto">
          WORKSPACE
          <br />
          {s.workspace.slice(0, 8)} · :{location.port}
        </small>
      </nav>
      <main>
        <header className="row">
          <select
            aria-label="切换项目"
            value={s.workspace}
            onChange={(e) => {
              const i = s.instances.find((i) => i.id === e.target.value);
              if (i)
                window.open(
                  "http://127.0.0.1:" + i.port + "/",
                  "_blank",
                  "noopener",
                );
            }}
          >
            {s.instances.map((i) => (
              <option key={i.id} value={i.id}>
                {i.name} · {i.port}
              </option>
            ))}
          </select>
          <span className="row branch">
            <GitBranch />
            {s.branch || "HEAD"}
          </span>
          <small className="ml-auto">{sync ? "● 实时同步" : "正在重连"}</small>
        </header>
        <article>
          <div className="row mb-4">
            <h1>{pages[page]}</h1>
            {page === 1 && p && (
              <select
                aria-label="适配计划"
                value={p.plan_id}
                onChange={(e) => open(e.target.value)}
              >
                {s.plans.map((t) => (
                  <option key={t.plan_id} value={t.plan_id}>
                    {t.plan_id} · v{t.revision}
                  </option>
                ))}
              </select>
            )}
          </div>
          {[0, 2, 5, 6, 7].includes(page) && (
            <Suspense fallback={<LoaderCircle />}>
              <Workbench key={page} page={page} go={go} notify={error} />
            </Suspense>
          )}
          {!p && [1, 3, 4].includes(page) && (
            <section className="empty">
              <Workflow />
              <h3>尚无适配计划</h3>
              <button
                className="primary"
                onClick={() =>
                  navigator.clipboard
                    .writeText(
                      "$hardware-adaptation 请根据当前工作区和我的适配目标，创建计划并持续更新节点进展。",
                    )
                    .then(() => error("已复制"))
                    .catch(() =>
                      error("请在 Codex 中输入 $hardware-adaptation"),
                    )
                }
              >
                复制给 Agent
              </button>
              <output>{err}</output>
            </section>
          )}
          {page === 0 && p && (
            <>
              <div className="summary">
                <span>
                  <Workflow />
                  计划 <b>{s.plans.length}</b>
                </span>
                <span>
                  <CircleCheck />
                  已完成{" "}
                  <b>
                    {all.filter((n) => n.status === "completed").length} /{" "}
                    {all.length}
                  </b>
                </span>
                <span className="running">
                  <LoaderCircle />
                  执行中 <b>{focus.length - attention.length}</b>
                </span>
                <span className="waiting">
                  <CircleAlert />
                  需关注 <b>{attention.length}</b>
                </span>
              </div>
              <div className="columns">
                <div>
                  {attention.length > 0 && (
                    <section className="attention">
                      {attention.map((n) => (
                        <button
                          className="task"
                          key={n.plan + n.id}
                          onClick={() => open(n.plan, n.id)}
                        >
                          <label className={n.status}>{status[n.status]}</label>
                          <div>
                            <b>{n.title}</b>
                            <p>{n.message}</p>
                          </div>
                          <ChevronRight />
                        </button>
                      ))}
                    </section>
                  )}
                  <h3>适配计划</h3>
                  {s.plans.map((t) => (
                    <section className="plan" key={t.plan_id}>
                      <button
                        className="planhead"
                        onClick={() => open(t.plan_id)}
                      >
                        <div>
                          <small>
                            {t.plan_id} · v{t.revision}
                          </small>
                          <h3>{t.goal}</h3>
                        </div>
                        <ArrowUpRight />
                      </button>
                      <div className="row">
                        <small>{t.target.identity}</small>
                      </div>
                      <div className="bars">
                        {t.steps.map((n) => (
                          <i key={n.id} className={n.status} title={n.title} />
                        ))}
                      </div>
                      {t.steps
                        .filter((n) =>
                          ["running", "verifying"].includes(n.status),
                        )
                        .map((n) => (
                          <button
                            className="task"
                            key={n.id}
                            onClick={() => open(t.plan_id, n.id)}
                          >
                            <label className={n.status}>
                              {status[n.status]}
                            </label>
                            <div>
                              <b>{n.title}</b>
                              <p>{n.message}</p>
                            </div>
                            <ChevronRight />
                          </button>
                        ))}
                      <button className="link" onClick={() => open(t.plan_id)}>
                        <Workflow />
                        查看流程
                        <span>
                          {
                            t.steps.filter((n) => n.status === "completed")
                              .length
                          }{" "}
                          / {t.steps.length}
                        </span>
                      </button>
                    </section>
                  ))}
                  {jobs.length > 0 && <h3>设备作业</h3>}
                  {jobs.map((j) => (
                    <button key={j.job.id} onClick={() => device(j.job.id)}>
                      <Monitor />
                      QEMU · {j.job.id.slice(0, 8)} · {j.job.phase}
                    </button>
                  ))}
                </div>
                <div>
                  <h3>最近动态</h3>
                  {feed}
                </div>
              </div>
            </>
          )}
          {p && (page === 1 || hasFlow) && (
            <div
              className="flow"
              style={{ display: page === 1 ? "flex" : "none" }}
            >
              <Suspense fallback="正在加载流程…">
                <Flow
                  key={p.plan_id}
                  p={p}
                  s={s}
                  selected={selected}
                  set={set}
                  device={device}
                />
              </Suspense>
            </div>
          )}
          {page === 2 && (
            <>
              <div className="row jobbar">
                {jobs.length > 0 && (
                  <select
                    aria-label="作业"
                    value={active?.job.id || ""}
                    onChange={(e) => target(e.target.value)}
                  >
                    {!active && <option value="">选择作业</option>}
                    {jobs.map((j) => (
                      <option key={j.job.id} value={j.job.id}>
                        QEMU · {j.job.id.slice(0, 8)} · {j.job.phase}
                      </option>
                    ))}
                  </select>
                )}
                {s.links
                  .filter((l) => l.job === active?.job.id)
                  .map((l) => (
                    <button
                      key={l.node + l.plan}
                      onClick={() => open(l.plan, l.node)}
                    >
                      {l.plan} / {l.node}
                    </button>
                  ))}
              </div>
              {online && active ? (
                <Device key={active.job.id} j={active} />
              ) : (
                <section className="empty">
                  <Monitor />
                  <h3>{online ? "当前没有可用作业" : "设备服务未连接"}</h3>
                  {p && (
                    <button onClick={() => go(4)}>
                      查看验收报告
                      <ChevronRight />
                    </button>
                  )}
                </section>
              )}
            </>
          )}
          {page === 3 && (
            <>
              <input
                placeholder="筛选计划、节点、阶段、作业或状态"
                value={filter}
                onChange={(e) => query(e.target.value)}
              />
              {feed}
            </>
          )}
          {page === 4 && p && <Reports s={s} open={open} device={device} />}
        </article>
      </main>
    </div>
  );
}
createRoot(document.getElementById("root")!).render(<App />);
