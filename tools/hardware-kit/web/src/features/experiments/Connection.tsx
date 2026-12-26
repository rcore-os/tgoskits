import { useState, useEffect, useRef } from "react";
import { type Data, call, Line, Warning, Tabs } from "./forms";
export function Connection({ on }: { on: (v: Data) => void }) {
  const [mode, choose] = useState(""),
    [url, write] = useState(""),
    [types, set] = useState<Data[]>([]),
    [err, fail] = useState(""),
    [ty, select] = useState("");
  const server = mode === "remote" ? url : mode;
  const [checked, check] = useState(false);
  const queryId = useRef(0);
  useEffect(() => {
    on({ server, boardType: ty, disabled: !!mode && !checked });
  }, [mode, server, ty, checked]);
  function reset() {
    queryId.current++;
    set([]);
    select("");
    check(false);
    fail("");
  }
  return (
    <Line>
      <b>本次运行</b>
      <Tabs
        values={{ "": "沿用配置", local: "本机", remote: "远程" }}
        value={mode}
        on={(v) => {
          choose(v);
          reset();
        }}
      />
      {mode === "remote" && (
        <input
          aria-label="实验室地址"
          placeholder="https://lab.example.org"
          value={url}
          onChange={(e) => {
            write(e.target.value);
            reset();
          }}
        />
      )}
      {mode && (
        <button
          disabled={!server}
          onClick={async () => {
            const id = ++queryId.current;
            try {
              const list = await call("boards", { server });
              if (id !== queryId.current) return;
              set(list);
              check(list.some((item: Data) => item.available > 0));
              fail(
                list.some((item: Data) => item.available > 0)
                  ? ""
                  : "暂无可用板型",
              );
            } catch (e) {
              if (id !== queryId.current) return;
              reset();
              fail(String(e));
            }
          }}
        >
          查询板型
        </button>
      )}
      {types.length > 0 && (
        <select value={ty} onChange={(e) => select(e.target.value)}>
          <option value="">沿用板型</option>
          {types.map((t) => (
            <option
              key={t.board_type}
              disabled={!t.available}
              value={t.board_type}
            >
              {t.board_type} · {t.available} 可用
            </option>
          ))}
        </select>
      )}
      <Warning text={err} />
    </Line>
  );
}
