import { useState } from "react";
import { useParams, useNavigate, useSearchParams } from "react-router-dom";
import type { State } from "../shared/model";
import Flow from "../features/plans/Flow";
import "../features/plans/plans.css";
export default function Plans({ s }: { s: State }) {
  const { id } = useParams(),
    navigate = useNavigate(),
    [params] = useSearchParams();
  const [initial] = useState(s.plans[0]?.plan_id);
  const p = s.plans.find((p) => p.plan_id === (id ?? initial)) ?? s.plans[0];
  if (!p) return <section className="blank">暂无开发计划</section>;
  return (
    <div className="flow">
      <div className="row">
        <select
          aria-label="选择计划"
          value={p.plan_id}
          onChange={(e) => navigate("/plans/" + e.target.value)}
        >
          {s.plans.map((plan) => (
            <option key={plan.plan_id} value={plan.plan_id}>
              {plan.goal}
            </option>
          ))}
        </select>
        <small>v{p.revision}</small>
        <span>{p.target.identity}</span>
      </div>
      <Flow
        key={p.plan_id}
        p={p}
        s={s}
        selected={params.getAll("node")}
        set={(ids) =>
          navigate(
            "/plans/" +
              p.plan_id +
              "?" +
              new URLSearchParams(ids.map((id) => ["node", id])),
          )
        }
        device={(id) => navigate("/console/" + id)}
      />
    </div>
  );
}
