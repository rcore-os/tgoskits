import { useState } from "react";
import { RunRow } from "../shared/Run";
import { title, useRuns } from "../shared/data";
export default function Runs() {
  const { data = [], error } = useRuns(),
    [q, search] = useState(""),
    [source, pick] = useState("");
  const matches = data.filter(
    (r) =>
      (!source || source === r.source) &&
      [title(r), r.id, r.reference, r.args.join(" ")]
        .join(" ")
        .toLowerCase()
        .includes(q.toLowerCase()),
  );
  return (
    <section>
      <div className="row">
        <input
          type="search"
          aria-label="搜索运行"
          placeholder="名称、命令或 ID"
          value={q}
          onChange={(e) => search(e.target.value)}
        />
        <select
          aria-label="来源"
          value={source}
          onChange={(e) => pick(e.target.value)}
        >
          <option value="">全部来源</option>
          <option value="agent">Agent</option>
          <option value="gui">Web</option>
          <option value="cli">CLI</option>
        </select>
        <small>{matches.length} 次运行</small>
      </div>
      {error && <p role="alert">{error.message}</p>}
      {matches.map((run) => (
        <RunRow run={run} key={run.id} />
      ))}
    </section>
  );
}
