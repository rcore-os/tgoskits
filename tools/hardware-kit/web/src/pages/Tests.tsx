import { useState, useEffect } from "react";
import { Play } from "lucide-react";
import {
  type Data,
  useData,
  Line,
  Warning,
  Tabs,
  systems,
} from "../features/experiments/forms";
import { Connection } from "../features/experiments/Connection";
import { useLaunch } from "../shared/data";
export default function TestPage() {
  const [os, system] = useState("arceos"),
    [kind, type] = useState("qemu"),
    launch = useLaunch();
  return (
    <div className="bench">
      <Line>
        <Tabs values={systems} value={os} on={system} />
        <Tabs
          values={{ qemu: "QEMU", board: "实体板" }}
          value={kind}
          on={type}
        />
      </Line>
      <Warning text={launch.error?.message ?? ""} />
      <fieldset disabled={launch.isPending}>
        <Tests
          key={os + kind}
          start={(action, p) => launch.mutate({ action, ...p })}
          os={os}
          kind={kind}
        />
      </fieldset>
    </div>
  );
}
function Tests({
  start,
  os,
  kind,
}: {
  start: (action: string, p: Data) => void;
  os: string;
  kind: string;
}) {
  const { rows, error } = useData("catalog", { os, kind });
  const [q, search] = useState(""),
    [arch, choose] = useState(""),
    [connection, connect] = useState<Data>({});
  const compatible = rows.filter(
    (c) =>
      !connection.boardType ||
      c.board.toLowerCase() === connection.boardType.toLowerCase() ||
      c.board
        .toLowerCase()
        .startsWith(connection.boardType.toLowerCase() + "-"),
  );
  const choices = [...new Set(compatible.flatMap((x) => x.archs || [x.board]))];
  useEffect(() => choose(""), [connection.boardType]);
  const matches = compatible.filter(
    (c) =>
      (!arch || (c.archs || [c.board]).includes(arch)) &&
      [c.name, c.group, c.board]
        .join(" ")
        .toLowerCase()
        .includes(q.toLowerCase()),
  );
  return (
    <>
      {kind === "board" && <Connection on={connect} />}
      <Line>
        <input
          type="search"
          placeholder="查找用例"
          value={q}
          onChange={(e) => search(e.target.value)}
        />
        <select
          aria-label="筛选架构或板卡"
          value={arch}
          onChange={(e) => choose(e.target.value)}
        >
          <option value="">全部目标</option>
          {choices.map((v) => (
            <option key={v}>{v}</option>
          ))}
        </select>
        <small>{matches.length} 个用例</small>
      </Line>
      <Warning text={error} />
      <section>
        {matches.length === 0 && <small>当前目标没有匹配的用例</small>}
        {matches.map((c) => (
          <Case
            key={JSON.stringify(c) + arch}
            c={c}
            arch={arch}
            disabled={!!connection.disabled}
            run={(a) =>
              start("test", { os, kind, case: c, arch: a, ...connection })
            }
          />
        ))}
      </section>
    </>
  );
}
function Case({
  c,
  arch,
  run,
  disabled,
}: {
  c: Data;
  arch: string;
  run: (arch: string) => void;
  disabled: boolean;
}) {
  const [target, choose] = useState(arch || c.archs?.[0]);
  return (
    <Line>
      <div>
        <small>{c.group === "." ? "" : c.group}</small>
        <b>{c.name}</b>
      </div>
      {c.board ? (
        <small>{c.board}</small>
      ) : (
        <select
          aria-label={c.name + " 架构"}
          value={target}
          onChange={(e) => choose(e.target.value)}
        >
          {c.archs.map((a: string) => (
            <option key={a}>{a}</option>
          ))}
        </select>
      )}
      <button disabled={disabled} onClick={() => run(target)}>
        <Play />
        运行
      </button>
    </Line>
  );
}
