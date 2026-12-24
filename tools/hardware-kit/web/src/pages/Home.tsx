import { Link } from "react-router-dom";
import {
  ArrowUpRight,
  ChevronRight,
  Plus,
  FlaskConical,
  TestTubes,
  SquareTerminal,
} from "lucide-react";
import { type State, status } from "../shared/model";
import { useExperiments, useRuns, time } from "../shared/data";
import { RunRow, Start } from "../shared/Run";

export default function Home({ s }: { s: State }) {
  const { data: runs = [], error } = useRuns(),
    experiments = useExperiments();
  const plan =
    s.plans.find((p) => p.plan_id === s.events[0]?.plan) ?? s.plans[0];
  const active = runs.filter((r) => r.active);
  return (
    <div className="home">
      <div className="actions row">
        <Link className="primary" to="/experiments/new">
          <Plus />
          新建实验
        </Link>
        <Link to="/tests">
          <TestTubes />
          选择测试
        </Link>
        <Link to="/console">
          <SquareTerminal />
          控制台
        </Link>
      </div>
      <div className="columns">
        <div className="stack">
          {error && <p role="alert">{error.message}</p>}
          {active.length > 0 && (
            <section>
              <Heading path="/console" title="运行中" />
              {active.map((r) => (
                <RunRow run={r} key={r.id} />
              ))}
            </section>
          )}
          <section>
            <Heading path="/experiments" title="实验" />
            {experiments.error && (
              <p role="alert">{experiments.error.message}</p>
            )}
            {experiments.data?.slice(0, 6).map((x) => (
              <div key={x.name} className="item">
                <FlaskConical />
                <Link className="grow" to={"/experiments/" + x.name}>
                  {x.name}
                </Link>
                <small>
                  {x.app ?? x.preset} {x.arch}
                </small>
                {x.error ? (
                  <span role="alert">{x.error}</span>
                ) : (
                  <Start experiment={x} />
                )}
              </div>
            ))}
            {!experiments.data?.length && (
              <Link className="blank" to="/experiments/new">
                <Plus />
                创建第一个实验
              </Link>
            )}
          </section>
          <section>
            <Heading path="/runs" title="最近运行" />
            {runs
              .filter((r) => !r.active)
              .slice(0, 6)
              .map((r) => (
                <RunRow run={r} key={r.id} />
              ))}
            {runs.every((r) => r.active) && <p className="blank">暂无记录</p>}
          </section>
        </div>
        <div className="stack">
          {plan && (
            <section>
              <Heading path={"/plans/" + plan.plan_id} title="开发计划" />
              <h3>{plan.goal}</h3>
              <div className="progress">
                {plan.steps.map((n) => (
                  <i key={n.id} className={n.status} title={n.title} />
                ))}
              </div>
              {plan.steps
                .filter((n) => !["completed", "skipped"].includes(n.status))
                .slice(0, 5)
                .map((n) => (
                  <Link
                    key={n.id}
                    className="item"
                    to={"/plans/" + plan.plan_id + "?node=" + n.id}
                  >
                    <span className={"tag " + n.status}>
                      {status[n.status]}
                    </span>
                    <strong>{n.title}</strong>
                    <ChevronRight />
                  </Link>
                ))}
            </section>
          )}
          <section>
            <Heading path="/activity" title="动态" />
            <Timeline s={s} limit={7} />
          </section>
        </div>
      </div>
    </div>
  );
}
function Heading({ path, title }: { path: string; title: string }) {
  return (
    <Link className="heading" to={path}>
      <h2>{title}</h2>
      <ArrowUpRight />
    </Link>
  );
}
export function ActivityPage({ s }: { s: State }) {
  return (
    <section>
      <Timeline s={s} />
    </section>
  );
}
function Timeline({ s, limit }: { s: State; limit?: number }) {
  if (!s.events.length) return <p className="blank">暂无动态</p>;
  return (
    <div className="timeline">
      {s.events.slice(0, limit).map((e) => (
        <Link
          key={e.seq}
          to={"/plans/" + e.plan + (e.node ? "?node=" + e.node : "")}
          className={e.kind}
        >
          <div className="row">
            <b>{status[e.kind] ?? e.kind}</b>
            <time>{time(e.ts)}</time>
          </div>
          <p>{e.message || e.node || e.plan}</p>
        </Link>
      ))}
    </div>
  );
}
