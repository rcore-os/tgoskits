import { useState, useEffect, useRef } from "react";
import { useParams, useNavigate } from "react-router-dom";
import { useQuery } from "@tanstack/react-query";
import {
  ExternalLink,
  Maximize,
  Minimize,
  Monitor,
  PanelBottom,
  SquareTerminal,
  Square,
  Expand,
  Shrink,
  RotateCw,
} from "lucide-react";
import { api, type State, type Job } from "../shared/model";
import { useRuns, useJobs, title, type Run, useLaunch } from "../shared/data";
import { Phase, Stop } from "../shared/Run";
import { useLog } from "../features/console/useLog";
import { Capture } from "../features/console/Capture";
import Display from "../features/console/Display";
import { Shell } from "../features/console/Shell";
import "../features/console/console.css";

export default function ConsolePage({ s }: { s: State }) {
  const { id } = useParams(),
    { data: runs = [] } = useRuns(),
    go = useNavigate();
  const jobs = useJobs(
    !id ||
      s.links.some((l) => l.job === id) ||
      !runs.some((r) => r.id === id && !r.job),
  );
  const items = jobs.data ?? [];
  const [pinned, pin] = useState<string>();
  const current =
    id ??
    pinned ??
    items.find((j) => j.job.phase === "running")?.job.id ??
    runs[0]?.id ??
    items[0]?.job.id;
  useEffect(() => {
    if (!id && current) pin(current);
  }, [id, current]);
  const run = runs.find((r) => r.id === current),
    job = items.find((j) => j.job.id === (run?.job ?? current));
  if (!current) return <section className="blank">暂无运行</section>;
  return (
    <div className="deck">
      <div className="row pick">
        <select
          aria-label="选择会话"
          value={current}
          onChange={(e) => go("/console/" + e.target.value)}
        >
          {items.map((j) => (
            <option key={j.job.id} value={j.job.id}>
              设备 · {j.job.id.slice(0, 8)}
            </option>
          ))}
          {runs.map((r) => (
            <option key={r.id} value={r.id}>
              {title(r)} · {r.id.slice(0, 8)}
            </option>
          ))}
        </select>
        {run && (
          <>
            <Phase run={run} />
            <small>{run.source}</small>
            <Stop run={run} key={current} />
          </>
        )}
        {job && (
          <>
            <small>{job.job.phase}</small>
            {job.job.phase === "running" && (
              <button
                className="danger"
                onClick={() => {
                  if (confirm("停止当前设备作业？"))
                    api("jobs/" + job.job.id + "/cancel", {}).catch((e) =>
                      alert(e.message),
                    );
                }}
              >
                <Square />
                停止
              </button>
            )}
          </>
        )}
      </div>
      {job || run ? (
        <Session key={current} id={current} job={job} run={run} />
      ) : (
        <p role="status">{jobs.isFetching ? "连接中" : "会话不可用"}</p>
      )}
    </div>
  );
}

function Session({ id, job, run }: { id: string; job?: Job; run?: Run }) {
  const { log, error } = useLog(run?.id);
  const uart = useQuery({
    queryKey: ["uart", job?.job.id],
    enabled: !!job,
    queryFn: async ({ signal }) =>
      (await api("jobs/" + job?.job.id + "/uart", undefined, signal)).text(),
    refetchInterval: job?.job.phase === "running" ? 1500 : false,
  });
  const launch = useLaunch();
  const video = job ? !!job.sequence : !!run?.display;
  const [preference, choose] = useState<"display" | "shell">(),
    [split, toggle] = useState(false),
    [size, resize] = useState(68),
    [full, setFull] = useState(false),
    [max, maximize] = useState(false);
  const screen = video && preference !== "shell";
  const root = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const sync = () => setFull(document.fullscreenElement === root.current);
    const escape = (e: KeyboardEvent) => {
      if (e.key === "Escape") maximize(false);
    };
    document.addEventListener("fullscreenchange", sync);
    window.addEventListener("keydown", escape);
    return () => {
      document.removeEventListener("fullscreenchange", sync);
      window.removeEventListener("keydown", escape);
    };
  }, []);
  const both = video && split;
  return (
    <>
      {(error || uart.error || launch.error) && (
        <span role="alert">
          {error || uart.error?.message || launch.error?.message}
        </span>
      )}
      <div
        className={"kvm " + (max ? "max " : "") + (full ? "full" : "")}
        ref={root}
      >
        <div className="controls">
          {video && (
            <button aria-pressed={screen} onClick={() => choose("display")}>
              <Monitor />
              显示器
            </button>
          )}
          <button aria-pressed={!screen} onClick={() => choose("shell")}>
            <SquareTerminal />
            Shell
          </button>
          {video && (
            <button
              aria-label="展开副视图"
              aria-pressed={both}
              onClick={() => toggle(!split)}
            >
              <PanelBottom />
            </button>
          )}
          <div className="grow" />
          <button
            aria-label="独立窗口"
            onClick={() => openWindow(id).catch((e) => alert(e.message))}
          >
            <ExternalLink />
          </button>
          {!full && (
            <button
              aria-label={max ? "还原布局" : "最大化"}
              onClick={() => maximize(!max)}
            >
              {max ? <Shrink /> : <Expand />}
            </button>
          )}
          <button
            aria-label={full ? "退出全屏" : "全屏"}
            onClick={() =>
              full
                ? document.exitFullscreen()
                : root.current?.requestFullscreen().catch(() => maximize(true))
            }
          >
            {full ? <Minimize /> : <Maximize />}
          </button>
        </div>
        <div
          className="panes"
          style={{
            gridTemplateRows: both
              ? size + "fr 8px " + (100 - size) + "fr"
              : "1fr",
          }}
        >
          {(job || video) && (
            <div hidden={!screen && !both} style={{ order: screen ? 0 : 2 }}>
              {job ? (
                <Display j={job} visible={screen || both} />
              ) : (
                <Capture id={id} visible={screen || both} />
              )}
            </div>
          )}
          {both && (
            <div
              role="separator"
              aria-label="调整副视图"
              aria-valuenow={size}
              tabIndex={0}
              className="handle"
              onPointerDown={(e) =>
                e.currentTarget.setPointerCapture(e.pointerId)
              }
              onPointerMove={(e) => {
                if (e.currentTarget.hasPointerCapture(e.pointerId)) {
                  const rect =
                    e.currentTarget.parentElement!.getBoundingClientRect();
                  resize(clamp(((e.clientY - rect.top) * 100) / rect.height));
                }
              }}
              onKeyDown={(e) => {
                if (e.key === "ArrowUp" || e.key === "ArrowDown")
                  resize(clamp(size + (e.key === "ArrowUp" ? -5 : 5)));
              }}
            />
          )}
          <div style={{ order: screen ? 2 : 0 }} hidden={screen && !both}>
            <Shell
              id={id}
              visible={!screen || both}
              live={!!log?.console}
              text={job ? (uart.data ?? "") : (log?.log ?? "")}
            />
          </div>
        </div>
      </div>
      {log && (
        <details className="meta">
          <summary>运行详情</summary>
          <div className="row">
            <code>{log.args.join(" ")}</code>
            <button onClick={() => navigator.clipboard.writeText(log.uri)}>
              复制引用
            </button>
            {log.repeatable && !log.active && (
              <button
                disabled={launch.isPending}
                onClick={() => launch.mutate({ action: "repeat", id })}
              >
                <RotateCw />
                重新运行
              </button>
            )}
          </div>
          <pre>
            {[
              log.reference,
              log.commit,
              log.ended ? "退出码 " + log.exit : null,
            ]
              .filter(Boolean)
              .join("\n")}
          </pre>
          {Object.entries(log.config ?? {}).map(([name, text]) => (
            <details key={name}>
              <summary>{name}</summary>
              <pre>{text}</pre>
            </details>
          ))}
          {log.events.length > 0 && (
            <pre>{log.events.map((e) => JSON.stringify(e)).join("\n")}</pre>
          )}
        </details>
      )}
    </>
  );
}
function clamp(percent: number) {
  return Math.max(25, Math.min(80, Math.round(percent)));
}
async function openWindow(id: string) {
  const popup = window.open(
    "about:blank",
    "_blank",
    "popup,width=1280,height=840",
  );
  if (!popup) throw Error("请允许弹出窗口");
  popup.opener = null;
  try {
    const key = await (await api("window", {})).json();
    popup.location.replace("/console/" + id + "#pair=" + key);
  } catch (error) {
    popup.close();
    throw error;
  }
}
