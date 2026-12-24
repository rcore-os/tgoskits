import { useNavigate } from "react-router-dom";
import { Reports } from "../features/plans/Evidence";
import type { State } from "../shared/model";
import "../features/plans/plans.css";
export default function ReportPage({ s }: { s: State }) {
  const go = useNavigate();
  return (
    <div className="stack">
      <Reports
        s={s}
        open={(p, n) => go("/plans/" + p + (n ? "?node=" + n : ""))}
        device={(id) => go("/console/" + id)}
      />
    </div>
  );
}
