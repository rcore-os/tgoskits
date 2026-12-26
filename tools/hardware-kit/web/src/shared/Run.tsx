import { useState } from "react";
import { Link } from "react-router-dom";
import { api } from "./model";
import { ChevronRight, Play, Square } from "lucide-react";
import {
  type Run,
  type Experiment,
  phase,
  time,
  title,
  useLaunch,
  useRuns,
  useJobs,
} from "./data";

export function RunRow({ run: r }: { run: Run }) {
  return (
    <Link className="item" to={"/console/" + r.id}>
      <Phase run={r} />
      <strong>{title(r)}</strong>
      <small>{r.source}</small>
      <time>{time(r.started)}</time>
      <ChevronRight />
    </Link>
  );
}
export function Phase({ run: r }: { run: Run }) {
  return (
    <span
      className={
        "phase " +
        (r.active
          ? "live"
          : r.canceled
            ? ""
            : r.exit === 0
              ? "success"
              : "error")
      }
    >
      {phase(r)}
    </span>
  );
}
export function Start({
  experiment: x,
  params = {},
  disabled = false,
}: {
  experiment: Experiment;
  params?: object;
  disabled?: boolean;
}) {
  const { data = [] } = useRuns(),
    launch = useLaunch();
  const jobs = useJobs(x.preset === "ubuntu-desktop" || x.preset === "local-terminal");
  const desktop = jobs.data?.find(
    (j) => j.project.experiment === x.name && j.job.phase === "running",
  );
  const run = data.find(
    (r) => r.active && r.args[0] === "experiment" && r.args[2] === x.name,
  );
  if (desktop)
    return (
      <>
        <Link to={"/console/" + desktop.job.id}>查看</Link>
        <StopJob id={desktop.job.id} />
      </>
    );
  if (run)
    return (
      <>
        <Link to={"/console/" + run.id}>查看</Link>
        <Stop run={run} />
      </>
    );
  if (x.kind === "board" && !Object.keys(params).length)
    return <Link to={"/experiments/" + x.name}>连接板卡</Link>;
  return (
    <>
      {launch.error && <small role="alert">{launch.error.message}</small>}
      <button
        className="primary"
        disabled={disabled || launch.isPending}
        onClick={() =>
          launch.mutate({ action: "run", name: x.name, ...params })
        }
      >
        <Play />
        运行
      </button>
    </>
  );
}
export function Stop({ run }: { run: Run }) {
  const action = useLaunch(),
    [sent, mark] = useState(false);
  if (!run.active || !(run.managed || run.source === "gui")) return null;
  return (
    <>
      {action.error && <span role="alert">{action.error.message}</span>}
      <button
        className="danger"
        disabled={sent || action.isPending}
        onClick={() => {
          if (confirm("停止 " + title(run) + "？"))
            action.mutate(
              { action: "cancel", id: run.id },
              { onSuccess: () => mark(true) },
            );
        }}
      >
        <Square />
        {sent ? "停止中" : "停止"}
      </button>
    </>
  );
}

export function StopJob({ id }: { id: string }) {
  return (
    <button
      className="danger"
      onClick={() => {
        if (confirm("停止当前设备作业？"))
          api("jobs/" + id + "/cancel", {}).catch((e) => alert(e.message));
      }}
    >
      <Square />
      停止
    </button>
  );
}
