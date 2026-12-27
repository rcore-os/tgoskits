import { useState, useEffect, useMemo } from "react";
import { Save } from "lucide-react";
import { JsonForms } from "@jsonforms/react";
import { vanillaCells, vanillaRenderers } from "@jsonforms/vanilla-renderers";
import Ajv from "ajv/dist/2020";
import { diffLines } from "diff";
import { type Data, call, useData, Line, Warning, Tabs } from "./forms";
const ajv = new Ajv({ strict: false, validateFormats: false, allErrors: true });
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

export default function Editor({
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
