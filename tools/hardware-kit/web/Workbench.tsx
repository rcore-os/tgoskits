import { Console } from "./Console";
import { useState, useEffect, useMemo, useRef } from "react";
import { Play, Copy, Plus, ChevronRight, Square, Save } from "lucide-react";
import { JsonForms } from "@jsonforms/react";
import { vanillaCells, vanillaRenderers } from "@jsonforms/vanilla-renderers";
import Ajv from "ajv/dist/2020";
import { diffLines } from "diff";
import { api } from "./model";
import "./workbench.css";

type Data = Record<string, any>;
type Props = {
  page: number;
  go: (i: number) => void;
  notify: (message: string) => void;
};
const ajv = new Ajv({ strict: false, validateFormats: false, allErrors: true });
const systems: Record<string, string> = {
  arceos: "ArceOS",
  starry: "StarryOS",
  axvisor: "Axvisor",
};
async function call(action: string, params: Data = {}) {
  const result = await (await api("workbench", { ...params, action })).json();
  if (result.error) throw Error(result.error);
  return result;
}
function useData(action: string, params: Data = {}, refresh = 0) {
  const [rows, set] = useState<Data[]>([]),
    [error, fail] = useState("");
  const key = JSON.stringify(params);
  useEffect(() => {
    if (!action) return;
    let off = false;
    set([]);
    fail("");
    async function poll() {
      try {
        const data = await call(action, JSON.parse(key));
        if (!off) {
          set(data);
          fail("");
        }
      } catch (e) {
        if (!off) fail(String(e));
      }
      if (!off && refresh) timer = window.setTimeout(poll, refresh);
    }
    let timer: number;
    poll();
    return () => {
      off = true;
      clearTimeout(timer);
    };
  }, [action, key, refresh]);
  return { rows, error };
}
function Line({ children }: { children: React.ReactNode }) {
  return <div className="benchline">{children}</div>;
}
function Warning({ text }: { text: string }) {
  return text ? <div role="alert">{text}</div> : null;
}
function Tabs({
  values,
  value,
  on,
}: {
  values: Record<string, string>;
  value: string;
  on: (v: string) => void;
}) {
  return (
    <div className="benchTabs">
      {Object.entries(values).map(([id, title]) => (
        <button key={id} aria-pressed={value === id} onClick={() => on(id)}>
          {title}
        </button>
      ))}
    </div>
  );
}
function Runs({ page, go, notify }: Props) {
  const { rows, error } = useData("runs", {}, 1800);
  const [chosen, pick] = useState(sessionStorage.run || "");
  const selected = rows.find((r) => r.id === chosen) || rows[0];
  const [log, set] = useState<Data>(),
    [err, fail] = useState("");
  const ref = useRef<HTMLPreElement>(null);
  useEffect(() => {
    if (!selected) return;
    let off = false,
      offset: number | undefined,
      timer: number;
    set(undefined);
    fail("");
    async function poll() {
      try {
        const data = await call("log", { id: selected.id, offset });
        if (off) return;
        const el = ref.current,
          follow =
            !el || el.scrollTop + el.clientHeight >= el.scrollHeight - 30;
        const more = offset !== undefined && data.offset - offset >= 65536;
        offset = data.offset;
        set((old) => ({
          ...data,
          log: ((old?.log || "") + data.log).slice(-160000),
        }));
        if (follow)
          requestAnimationFrame(() => {
            if (ref.current) ref.current.scrollTop = ref.current.scrollHeight;
          });
        if (data.active || more)
          timer = window.setTimeout(poll, more ? 30 : 650);
      } catch (e) {
        if (!off) fail(String(e));
      }
    }
    if (page === 7) poll();
    return () => {
      off = true;
      clearTimeout(timer);
    };
  }, [selected?.id, page]);
  const active = rows.filter((r) => r.active).length;
  return (
    <>
      <Warning text={error || err} />
      <section>
        <Line>
          <h2>正在运行 · {active}</h2>
          {page === 0 && (
            <button onClick={() => go(7)}>
              全部记录 <ChevronRight />
            </button>
          )}
        </Line>
        {!rows.length && <small>暂无运行记录</small>}
        <div className="runlist">
          {(page === 0
            ? [
                ...rows.filter((r) => r.active),
                ...rows.filter((r) => !r.active),
              ].slice(0, 4)
            : rows
          ).map((r) => (
            <button
              className="runrow"
              key={r.id}
              aria-pressed={page === 7 && selected.id === r.id}
              onClick={() => {
                pick(r.id);
                sessionStorage.run = r.id;
                go(7);
              }}
            >
              <span
                className={r.active ? "live" : r.exit === 0 ? "pass" : "fail"}
              >
                {r.active
                  ? "运行中"
                  : r.canceled
                    ? "已停止"
                    : r.exit === 0
                      ? "通过"
                      : r.ended
                        ? "失败"
                        : "已中断"}
              </span>
              <small>
                {
                  { agent: "Agent", cli: "终端", gui: "网页" }[
                    r.source as string
                  ]
                }
              </small>
              <code>{r.args.join(" ")}</code>
              <time>
                {new Date(r.started * 1000).toLocaleString("zh-CN", {
                  hour12: false,
                })}
              </time>
            </button>
          ))}
        </div>
      </section>
      {page === 7 && log?.console && log.id === selected?.id && <Console id={log.id} />}
      {page === 7 && log && (
        <section>
          <Line>
            <b>运行输出</b>
            <small>{log.id.slice(0, 8)}</small>
            {log.repeatable && !log.active && (
              <button
                onClick={async () => {
                  try {
                    const r = await call("repeat", { id: log.id });
                    sessionStorage.run = r.id;
                    pick(r.id);
                  } catch (e) {
                    fail(String(e));
                  }
                }}
              >
                <Play />
                再次运行
              </button>
            )}
            <button
              onClick={() =>
                navigator.clipboard
                  .writeText(
                    "请分析这次运行并定位问题。执行 cargo xtask hardware context '" +
                      log.uri +
                      "'",
                  )
                  .then(() => notify("已复制运行引用"))
              }
            >
              <Copy />
              复制给 Agent
            </button>
            {log.active && log.source === "gui" && (
              <button
                onClick={() =>
                  call("cancel", { id: log.id }).catch((e) => fail(String(e)))
                }
              >
                <Square />
                停止
              </button>
            )}
          </Line>
          <code>cargo xtask {log.args.join(" ")}</code>
          {log.reference && <small>{log.reference}</small>}
          <div className="steps">
            {log.events.slice(-12).map((e: Data, i: number) => (
              <small
                key={i}
                className={e.status === "failed" ? "fail" : "live"}
              >
                {e.name} · {e.status}
              </small>
            ))}
          </div>
          <pre className="output" ref={ref}>
            {log.log.replace(/\x1b\[[0-9;]*[a-zA-Z]/g, "")}
          </pre>
        </section>
      )}
    </>
  );
}

function Connection({ on }: { on: (v: Data) => void }) {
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

function Form({
  schema,
  data,
  on,
}: {
  schema: Data;
  data: Data;
  on: (data: Data) => void;
}) {
  const simple = useMemo(() => {
    function normalize(s: any): any {
      if (Array.isArray(s)) return s.map(normalize);
      if (!s || typeof s !== "object") return s;
      if (s.anyOf?.length === 2 && s.anyOf[1].type === "null")
        return normalize(s.anyOf[0]);
      const result: Data = {};
      for (const [k, v] of Object.entries(s)) {
        if (["description", "default", "$schema"].includes(k)) continue;
        result[k] = k === "type" && Array.isArray(v) ? v[0] : normalize(v);
      }
      return result;
    }
    const out = normalize(schema);
    const titles: Record<string, string> = {
      id: "设备编号",
      board_type: "板型",
      disabled: "停用",
      notes: "备注",
      serial: "串口",
      boot: "启动方式",
      power_management: "电源管理",
      log: "日志级别",
      package: "构建包",
      target: "编译目标",
      max_cpu_num: "最大 CPU 数",
      features: "功能",
      args: "QEMU 参数",
      timeout: "超时（秒）",
      server: "板卡服务器",
      port: "端口",
      vm_configs: "客体配置",
      cmdline: "内核命令行",
      tags: "标签",
      rustflags: "编译参数",
      fail_regex: "失败判定",
      success_regex: "成功判定",
    };
    const keys = Object.keys(out.properties || {});
    // Prefer fields relevant to this document. Keep optional settings accessible.
    const priority = [
      "id",
      "board_type",
      "disabled",
      "notes",
      "serial",
      "power_management",
      "boot",
      "package",
      "target",
      "log",
      "max_cpu_num",
      "server",
      "port",
      "timeout",
      "cmdline",
      "uefi",
      "to_bin",
      "args",
      "vm_configs",
    ];
    const ordered = [
      ...new Set([...priority, ...Object.keys(data), ...keys]),
    ].filter((k) => keys.includes(k));
    out.properties = Object.fromEntries(
      ordered.map((k) => [
        k,
        {
          ...out.properties[k],
          title: titles[k] || out.properties[k].title || k,
        },
      ]),
    );
    return out;
  }, [schema]);
  const ui = useMemo(
    () => ({
      type: "VerticalLayout",
      elements: Object.entries(simple.properties).map(([k, field]) => ({
        type: "Control",
        scope: "#/properties/" + k,
        label: (field as Data).title,
      })),
    }),
    [simple],
  );
  return (
    <div className="configForm">
      <JsonForms
        schema={simple}
        uischema={ui}
        data={data}
        ajv={ajv}
        validationMode="NoValidation"
        renderers={vanillaRenderers}
        cells={vanillaCells}
        onChange={(e) => on(e.data)}
      />
    </div>
  );
}

function Editor({
  target,
  close,
  done,
}: {
  target: Data;
  close: () => void;
  done: () => void;
}) {
  const [config, load] = useState<Data>(),
    [data, set] = useState<Data>({}),
    [text, write] = useState(""),
    [mode, tab] = useState("form"),
    [err, fail] = useState(""),
    [saveAs, rename] = useState("");
  const board = target.local;
  const ports = useData(board ? "scan" : "");
  useEffect(() => {
    let off = false;
    (async () => {
      const cfg = board
        ? {
            schema: await call("schema"),
            data: target.data,
            text: JSON.stringify(target.data, null, 2),
          }
        : await call("edit", target);
      if (!off) {
        load(cfg);
        set(cfg.data);
        write(cfg.text);
        tab(cfg.schema ? "form" : "raw");
      }
    })().catch((e) => fail(String(e)));
    return () => {
      off = true;
    };
  }, [target]);
  async function switchTo(v: string) {
    try {
      fail("");
      if (v === mode) return;
      if (mode === "form") {
        const raw = board
          ? JSON.stringify(data, null, 2)
          : (await call("preview", { ...target, text, data })).text;
        write(raw);
      } else if (v === "form") {
        set(board ? JSON.parse(text) : (await call("parse", { text })).data);
      }
      tab(v);
    } catch (e) {
      fail(String(e));
    }
  }
  return (
    <section>
      <Line>
        <h2>
          {target.path ||
            target.id ||
            (target.file
              ? target.name + " / " + target.file + ".toml"
              : "登记实体板")}
        </h2>
        <button onClick={close}>关闭</button>
      </Line>
      <Warning text={err} />
      {config && (
        <>
          <Line>
            <Tabs
              values={{
                ...(config.schema ? { form: "表单" } : {}),
                raw: board ? "JSON" : "TOML",
                diff: "检查变更",
              }}
              value={mode}
              on={switchTo}
            />
            {mode !== "diff" && (
              <button className="primary" onClick={() => switchTo("diff")}>
                预览保存
              </button>
            )}
          </Line>
          {mode === "form" && (
            <>
              {board && (
                <select
                  aria-label="选择串口"
                  value=""
                  onChange={(e) => {
                    const p = ports.rows[+e.target.value];
                    set({
                      ...data,
                      serial: {
                        key: {
                          kind: p.primary_key_kind,
                          value: p.primary_key_value,
                        },
                        baud_rate: 115200,
                      },
                    });
                  }}
                >
                  <option value="" disabled>
                    从本机串口选择
                  </option>
                  {ports.rows.map((p, i) => (
                    <option key={i} value={i}>
                      {p.label}
                    </option>
                  ))}
                </select>
              )}
              <Form schema={config.schema} data={data} on={set} />
            </>
          )}
          {mode === "raw" && (
            <textarea
              spellCheck={false}
              value={text}
              onChange={(e) => write(e.target.value)}
            />
          )}
          {mode === "diff" && (
            <>
              <pre className="output">
                {diffLines(config.text, text).map((p, i) => (
                  <span
                    key={i}
                    className={p.added ? "pass" : p.removed ? "fail" : ""}
                  >
                    {p.value}
                  </span>
                ))}
              </pre>
              <Line>
                {target.path && (
                  <input
                    placeholder="另存为文件名（可选）"
                    value={saveAs}
                    onChange={(e) => rename(e.target.value)}
                  />
                )}
                <button
                  className="primary"
                  onClick={async () => {
                    try {
                      if (board)
                        await call("register", {
                          id: target.id,
                          data: JSON.parse(text),
                        });
                      else
                        await call("save", {
                          ...target,
                          original: config.text,
                          text,
                          saveAs,
                        });
                      done();
                    } catch (e) {
                      fail(String(e));
                    }
                  }}
                >
                  <Save />
                  {saveAs ? "另存为" : board ? "保存登记" : "保存到原文件"}
                </button>
              </Line>
            </>
          )}
        </>
      )}
    </section>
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
function NewExperiment({
  os,
  create,
}: {
  os: string;
  create: (p: Data) => void;
}) {
  const { rows, error } = useData("templates", { os });
  const [preset, pick] = useState(""),
    [name, write] = useState("");
  return (
    <>
      <Warning text={error} />
      <Line>
        <select
          aria-label="基础模板"
          value={preset}
          onChange={(e) => pick(e.target.value)}
        >
          <option value="">选择基础模板</option>
          {rows.map((t) => (
            <option key={t.name} value={t.name}>
              {t.name} · {t.target.split("-")[0]}
            </option>
          ))}
        </select>
        <input
          placeholder="实验名"
          value={name}
          onChange={(e) => write(e.target.value)}
        />
        <button
          className="primary"
          disabled={!preset || !name}
          onClick={() => create({ name, os, preset })}
        >
          <Plus />
          创建实验
        </button>
      </Line>
    </>
  );
}
function Experiment({
  row,
  edit,
  start,
  clone,
}: {
  row: Data;
  edit: (t: Data) => void;
  start: (a: string, p: Data) => void;
  clone: (v: Data) => void;
}) {
  const { name, kind, os, preset } = row;
  const [open, toggle] = useState(false),
    [files, set] = useState<string[]>([]),
    [connection, connect] = useState<Data>({});
  return (
    <section>
      <Line>
        <div>
          <b>{name}</b>
          <small>
            {systems[os]} · {preset}
          </small>
        </div>
        {row.error ? (
          <Warning text={row.error} />
        ) : (
          <>
            <button
              onClick={async () => {
                set(await call("files", { name }));
                toggle(!open);
              }}
            >
              编辑配置
            </button>
            <button
              onClick={() => {
                const dest = prompt("新实验名", name + "-copy");
                if (dest) clone({ name, new: dest });
              }}
            >
              另存为
            </button>
            <button onClick={() => start("build", { name })}>构建</button>
            <button
              className="primary"
              disabled={connection.disabled}
              onClick={() => start("run", { name, ...connection })}
            >
              <Play />
              运行
            </button>
          </>
        )}
      </Line>
      {kind === "board" && <Connection on={connect} />}
      {open && (
        <Line>
          {files.map((file) => (
            <button key={file} onClick={() => edit({ name, file })}>
              {file}.toml
            </button>
          ))}
        </Line>
      )}
    </section>
  );
}
function Sources({ os, edit }: { os: string; edit: (t: Data) => void }) {
  const { rows, error } = useData("sources", { os });
  const [q, search] = useState("");
  return (
    <>
      <Warning text={error} />
      <Line>
        <input
          type="search"
          placeholder="查找项目 TOML"
          value={q}
          onChange={(e) => search(e.target.value)}
        />
      </Line>
      <section>
        {rows
          .filter((f) => f.path.includes(q))
          .map((f) => (
            <Line key={f.path}>
              <code>{f.path}</code>
              <button onClick={() => edit({ path: f.path, os })}>编辑</button>
            </Line>
          ))}
      </section>
    </>
  );
}
function Local({ edit }: { edit: (t: Data) => void }) {
  const { rows, error } = useData("local");
  return (
    <section>
      <Line>
        <h2>本机实体板</h2>
        <button
          onClick={() =>
            edit({
              local: true,
              data: {
                id: "",
                board_type: "",
                power_management: { kind: "manual" },
                boot: { kind: "uboot" },
                disabled: true,
              },
            })
          }
        >
          <Plus />
          登记实体板
        </button>
      </Line>
      <Warning text={error} />
      {rows.map((b) => (
        <Line key={b.id}>
          <b>{b.id}</b>
          <small>
            {b.board_type} · {b.disabled ? "已停用" : "已启用"}
          </small>
          <button onClick={() => edit({ local: true, id: b.id, data: b })}>
            编辑
          </button>
        </Line>
      ))}
    </section>
  );
}
export default function Workbench(props: Props) {
  const { page, go, notify } = props;
  const [os, system] = useState("arceos"),
    [kind, type] = useState("qemu"),
    [mode, tab] = useState("list"),
    [target, edit] = useState<Data>(),
    [err, fail] = useState(""),
    [version, refresh] = useState(0),
    [busy, wait] = useState(false);
  const { rows, error } = useData(page === 5 ? "list" : "", { version }, 4000);
  function done() {
    edit(undefined);
    refresh((v) => v + 1);
    notify("已保存");
  }
  async function submit(action: string, p: Data) {
    if (busy) return;
    wait(true);
    fail("");
    try {
      const result = await call(action, p);
      if (result.id) {
        sessionStorage.run = result.id;
        go(7);
      } else {
        refresh((v) => v + 1);
        notify("已创建 " + result.name);
      }
    } catch (e) {
      fail(String(e));
    } finally {
      wait(false);
    }
  }
  return (
    <div className="bench">
      <Warning text={err || error} />
      {target ? (
        <Editor target={target} done={done} close={() => edit(undefined)} />
      ) : (
        <>
          {page === 0 && (
            <Line>
              <button className="primary" onClick={() => go(5)}>
                <Plus />
                新建实验
              </button>
              <button onClick={() => go(6)}>
                <Play />
                选择测试用例
              </button>
              <button onClick={() => go(2)}>设备控制</button>
              <button onClick={() => go(1)}>适配流程</button>
            </Line>
          )}
          {(page === 0 || page === 7) && <Runs {...props} />}
          {page === 2 && <Local edit={edit} />}
          {page === 5 && (
            <Line>
              <Tabs
                values={{ list: "我的实验", sources: "项目原文件" }}
                value={mode}
                on={tab}
              />
            </Line>
          )}
          {(page === 5 || page === 6) && (
            <Line>
              <Tabs values={systems} value={os} on={system} />
              {page === 6 && (
                <Tabs
                  values={{ qemu: "QEMU", board: "实体板" }}
                  value={kind}
                  on={type}
                />
              )}
            </Line>
          )}
          {page === 5 &&
            (mode === "list" ? (
              <NewExperiment
                key={os}
                os={os}
                create={(p) => submit("create", p)}
              />
            ) : (
              <Sources os={os} edit={edit} />
            ))}
          {page === 5 &&
            mode === "list" &&
            rows.map((r) => (
              <Experiment
                key={r.name}
                row={r}
                edit={edit}
                start={submit}
                clone={(p) => submit("clone", p)}
              />
            ))}
          {page === 6 && (
            <Tests key={os + kind} start={submit} os={os} kind={kind} />
          )}
        </>
      )}
    </div>
  );
}
