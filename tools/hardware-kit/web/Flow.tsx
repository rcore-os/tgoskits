import { useState, useEffect, useMemo, useRef } from "react";
import {
  ReactFlow,
  Background,
  Controls,
  MiniMap,
  Handle,
  Position,
  MarkerType,
  type Node,
  type ReactFlowInstance,
} from "@xyflow/react";
import "@xyflow/react/dist/style.css";
import ELK from "elkjs/lib/elk-api";
import workerUrl from "elkjs/lib/elk-worker.min.js?url";
import {
  Copy,
  ChevronRight,
  ChevronDown,
  List,
  Workflow,
  X,
  ArrowRight,
  ArrowLeft,
  Search,
  CheckSquare,
} from "lucide-react";
import { Evidence } from "./Evidence";
import { status, type Plan, type State } from "./model";
const elk = new ELK({ workerUrl });
const types = {
  step: ({ data }: { data: Record<string, unknown> }) => (
    <div className={"cardnode " + data.status}>
      <Handle type="target" position={Position.Left} />
      <div className="row">
        <i />
        <span className="truncate">{String(data.tag)}</span>
        <span className="ml-auto">{status[String(data.status)]}</span>
      </div>
      <strong title={String(data.title)}>{String(data.title)}</strong>
      <Handle type="source" position={Position.Right} />
    </div>
  ),
};
type Props = {
  p: Plan;
  s: State;
  selected: string[];
  set: (v: string[]) => void;
  device: (job: string) => void;
};
export default function Flow({ p, s, selected, set, device }: Props) {
  const [list, toggle] = useState(
      () => matchMedia("(max-width: 760px)").matches,
    ),
    [multiSelect, multiMode] = useState(false),
    [collapsed, collapse] = useState<string[]>([]),
    [q, search] = useState(""),
    [note, edit] = useState(""),
    [toast, say] = useState("");
  const [positions, layout] = useState<
    Record<string, { x: number; y: number }>
  >({});
  const view = useRef<Pick<ReactFlowInstance, "fitView" | "setCenter"> | null>(
    null,
  );
  useEffect(() => {
    const width = matchMedia("(max-width: 760px)");
    const switchLayout = () => toggle(width.matches);
    width.addEventListener("change", switchLayout);
    return () => width.removeEventListener("change", switchLayout);
  }, []);
  const map = useRef<HTMLDivElement>(null);
  const stages = p.stages || [],
    stepMap = new Map(p.steps.map((n) => [n.id, n]));
  const group = (id: string) => {
    const stage = stepMap.get(id)?.stage;
    return stage && collapsed.includes(stage) ? "@" + stage : id;
  };
  const members = p.steps.filter(
    (n) => selected.includes(n.id) || selected.includes("@" + n.stage),
  );
  const chosen = new Set(members.map((n) => n.id));
  const before = [...new Set(members.flatMap((n) => n.needs))].filter(
    (id) => !chosen.has(id),
  );
  const after = p.steps
    .filter((n) => !chosen.has(n.id) && n.needs.some((id) => chosen.has(id)))
    .map((n) => n.id);
  const related = new Set([...before, ...after]);
  const selection = selected.join(":");
  useEffect(() => {
    edit("");
    say("");
  }, [selection]);
  useEffect(() => {
    if (list || !map.current) return;
    const element = map.current;
    const observer = new ResizeObserver(() => {
      if (element.clientWidth === 0) return;
      const selectedNode = selected.at(-1);
      const pos = selectedNode && positions[group(selectedNode)];
      if (pos)
        view.current?.setCenter(pos.x + 110, pos.y + 44, {
          zoom: Math.max(0.86, Math.min(1, element.clientWidth / 830)),
          duration: 180,
        });
      else view.current?.fitView({ maxZoom: 1, padding: 0.09, duration: 180 });
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, [selection, positions, list]);
  const ids = [...new Set(p.steps.map((n) => group(n.id)))];
  const edges = [
    ...new Set(
      p.steps.flatMap((n) =>
        n.needs.map((id) => group(id) + ":" + group(n.id)),
      ),
    ),
  ]
    .map((pair) => {
      const [source, target] = pair.split(":"),
        hot = selected.some((id) => [source, target].includes(group(id)));
      return {
        id: pair,
        source,
        target,
        animated: hot,
        style: {
          stroke: hot ? "#52dfba" : "#566882",
          strokeWidth: hot ? 2 : 1.5,
        },
        markerEnd: {
          type: MarkerType.ArrowClosed,
          color: hot ? "#52dfba" : "#566882",
        },
      };
    })
    .filter((e) => e.source !== e.target);
  const structure = JSON.stringify([ids, edges.map((e) => e.id)]);
  useEffect(() => {
    let current = true;
    elk
      .layout({
        id: "root",
        layoutOptions: {
          "elk.algorithm": "layered",
          "elk.direction": "RIGHT",
          "elk.spacing.nodeNode": "36",
          "elk.layered.spacing.nodeNodeBetweenLayers": "68",
        },
        children: ids.map((id) => ({ id, width: 220, height: 88 })),
        edges: edges.map((e) => ({
          id: e.id,
          sources: [e.source],
          targets: [e.target],
        })),
      })
      .then((r) => {
        if (current) {
          layout(
            Object.fromEntries(
              r.children!.map((n) => [n.id, { x: n.x!, y: n.y! }]),
            ),
          );
        }
      })
      .catch(() => {
        if (current) toggle(true);
      });
    return () => {
      current = false;
    };
  }, [structure]);
  const nodes: Node[] = ids.map((id) => {
    const n = stepMap.get(id),
      st = stages.find((t) => t.id === (n ? n.stage : id.slice(1))),
      children = p.steps.filter((item) => item.stage === st?.id);
    const aggregate = [
      "failed",
      "blocked",
      "waiting",
      "running",
      "verifying",
      "pending",
      "completed",
      "skipped",
    ].find((k) => children.some((c) => c.status === k));
    return {
      id,
      position: positions[id] || { x: 0, y: 0 },
      type: "step",
      selected: selected.some((x) => group(x) === id),
      className: related.has(id) ? "related" : "",
      data: {
        title: n?.title || st?.title,
        tag: n ? st?.title || n.id : children.length + " 个节点",
        status: n?.status || aggregate,
      },
    };
  });
  function choose(id: string, multi = false) {
    set(
      multi || multiSelect
        ? selected.includes(id)
          ? selected.filter((x) => x !== id)
          : [...selected, id]
        : [id],
    );
  }
  function locate(id: string) {
    choose(id);
    const stage = stepMap.get(id)?.stage;
    if (stage) collapse((v) => v.filter((k) => k !== stage));
  }
  const entries = useMemo(
    () =>
      p.steps.filter((n) =>
        (n.title + n.id).toLowerCase().includes(q.toLowerCase()),
      ),
    [q, p],
  );
  const files = s.files.filter(
    (f) => f.plan === p.plan_id && chosen.has(f.node),
  );
  const refs = selected.map(
    (id) =>
      "tgos://workspace/" +
      s.workspace +
      "/plan/" +
      p.plan_id +
      (id.startsWith("@") ? "/stage/" + id.slice(1) : "/node/" + id) +
      "?rev=" +
      p.revision,
  );
  const links = s.links.filter(
    (l) => l.plan === p.plan_id && members.some((n) => n.id === l.node),
  );
  function copy(mode: string) {
    const text =
      mode === "ref"
        ? refs.join("\n")
        : [
            s.name + " / " + s.branch + " / " + p.plan_id + " · v" + p.revision,
            p.goal,
            ...members.map(
              (n) =>
                n.title +
                " [" +
                status[n.status] +
                "] " +
                n.message +
                (mode === "full"
                  ? "\n验收：" +
                    n.acceptance +
                    "\n依赖：" +
                    n.needs.join(", ") +
                    "\n后续：" +
                    p.steps
                      .filter((m) => m.needs.includes(n.id))
                      .map((m) => m.title)
                      .join(", ")
                  : ""),
            ),
            ...(mode === "full"
              ? [
                  ...links.map((l) => "运行 " + l.run),
                  ...files.map(
                    (f) => "证据 " + f.name + " · SHA-256 " + f.digest,
                  ),
                ]
              : []),
            note ? "我的要求：" + note : "请查看所选任务的最新上下文。",
            ...refs.map(
              (ref) =>
                "python3 -B tools/hardware-kit/hardware.py context '" +
                ref +
                "' --json",
            ),
          ].join("\n");
    if (!navigator.clipboard) {
      window.prompt("复制以下内容", text);
      return;
    }
    navigator.clipboard
      .writeText(text)
      .then(() => say("已复制，可粘贴给 Agent"))
      .catch(() => window.prompt("复制以下内容", text));
  }
  return (
    <>
      <div className="row toolbar">
        <div className="segment">
          {[false, true].map((v) => (
            <button
              key={String(v)}
              aria-pressed={list === v}
              onClick={() => {
                toggle(v);
                search("");
              }}
            >
              {v ? <List /> : <Workflow />}
              {v ? "列表" : "流程图"}
            </button>
          ))}
        </div>
        <div className="searchbox">
          <Search />
          <input
            aria-label="定位节点"
            placeholder="查找节点"
            value={q}
            onChange={(e) => search(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") search("");
              if (e.key === "Enter" && entries.length) {
                locate(entries[0].id);
                search("");
              }
            }}
          />
          {q && !list && (
            <div className="matches">
              {entries.length ? (
                entries.map((n) => (
                  <button
                    key={n.id}
                    onClick={() => {
                      locate(n.id);
                      search("");
                    }}
                  >
                    {n.title}
                  </button>
                ))
              ) : (
                <small>未找到节点</small>
              )}
            </div>
          )}
        </div>
        <button
          className="multi"
          aria-pressed={multiSelect}
          onClick={() => multiMode(!multiSelect)}
        >
          <CheckSquare />
          {multiSelect ? "完成" : "多选"}
        </button>
      </div>
      <div className="diagram">
        <div className="board" hidden={list}>
          <div className="stages">
            {stages.map((t) => (
              <div className="stage" key={t.id}>
                <button
                  aria-label={
                    (collapsed.includes(t.id) ? "展开" : "折叠") + t.title
                  }
                  aria-expanded={!collapsed.includes(t.id)}
                  onClick={() =>
                    collapse(
                      collapsed.includes(t.id)
                        ? collapsed.filter((id) => id !== t.id)
                        : [...collapsed, t.id],
                    )
                  }
                >
                  {collapsed.includes(t.id) ? (
                    <ChevronRight />
                  ) : (
                    <ChevronDown />
                  )}
                </button>
                <button
                  aria-pressed={selected.includes("@" + t.id)}
                  onClick={() => choose("@" + t.id)}
                >
                  {t.title}
                  <small>
                    {p.steps.filter((n) => n.stage === t.id).length}
                  </small>
                </button>
              </div>
            ))}
          </div>
          <div className="map" ref={map}>
            <ReactFlow
              nodes={nodes}
              edges={edges}
              nodeTypes={types}
              onInit={(i) => {
                view.current = i;
              }}
              onPaneClick={() => set([])}
              nodesDraggable={false}
              nodesConnectable={false}
              minZoom={0.04}
              maxZoom={2}
              colorMode="dark"
              onNodeClick={(e, n) =>
                choose(n.id, e.shiftKey || e.ctrlKey || e.metaKey)
              }
              onNodeDoubleClick={(_, n) =>
                collapse(collapsed.filter((k) => "@" + k !== n.id))
              }
              onlyRenderVisibleElements
            >
              <Background color="#344156" gap={22} />
              <Controls showInteractive={false} />
              {ids.length > 10 && (
                <MiniMap
                  pannable
                  zoomable
                  nodeColor="#539f98"
                  maskColor="#0c142187"
                />
              )}
            </ReactFlow>
          </div>
        </div>
        {list && (
          <div className="list">
            {[...stages, { id: "", title: "任务" }].map((t) => {
              const items = entries.filter((n) => (n.stage || "") === t.id);
              if (!items.length) return null;
              return (
                <div key={t.id}>
                  {t.id && (
                    <div className="stage">
                      <button
                        aria-label={
                          (collapsed.includes(t.id) ? "展开" : "折叠") + t.title
                        }
                        onClick={() =>
                          collapse(
                            collapsed.includes(t.id)
                              ? collapsed.filter((id) => id !== t.id)
                              : [...collapsed, t.id],
                          )
                        }
                      >
                        {collapsed.includes(t.id) ? (
                          <ChevronRight />
                        ) : (
                          <ChevronDown />
                        )}
                      </button>
                      <button onClick={() => choose("@" + t.id)}>
                        {t.title}
                        <small>
                          {items.filter((n) => n.status === "completed").length}{" "}
                          / {items.length}
                        </small>
                      </button>
                    </div>
                  )}
                  {(!collapsed.includes(t.id) || q) &&
                    items.map((n) => (
                      <button
                        key={n.id}
                        aria-pressed={chosen.has(n.id)}
                        className="task"
                        onClick={(e) => choose(n.id, e.shiftKey)}
                      >
                        <label className={n.status}>{status[n.status]}</label>
                        <b>{n.title}</b>
                        {multiSelect ? (
                          <input
                            type="checkbox"
                            readOnly
                            checked={chosen.has(n.id)}
                            tabIndex={-1}
                          />
                        ) : (
                          <ChevronRight />
                        )}
                      </button>
                    ))}
                </div>
              );
            })}
            {!entries.length && <p>未找到节点</p>}
          </div>
        )}
        {!!selected.length && (!multiSelect || !!members.length) && (
          <aside className={"detail" + (multiSelect ? " picking" : "")}>
            <div className="row detailhead">
              <b>
                {members.length > 1
                  ? "已选 " + members.length + " 项"
                  : "任务详情"}
              </b>
              <button
                aria-label="关闭详情"
                className="ml-auto"
                onClick={() => {
                  set([]);
                  edit("");
                  say("");
                }}
              >
                <X />
              </button>
            </div>
            <div className="scroll" key={selection}>
              {selected
                .filter((id) => id.startsWith("@"))
                .map((id) => (
                  <h3 key={id}>
                    {stages.find((t) => t.id === id.slice(1))?.title}
                  </h3>
                ))}
              {!members.length && <p>该节点已移除</p>}
              {members.map((n) => (
                <section key={n.id}>
                  <label className={n.status}>{status[n.status]}</label>
                  <h3>{n.title}</h3>
                  {n.message && <p>{n.message}</p>}
                  <small>验收条件</small>
                  <p>{n.acceptance}</p>
                  <Evidence
                    s={s}
                    plan={p.plan_id}
                    node={n.id}
                    device={device}
                  />
                </section>
              ))}
              {[before, after].map(
                (ids, i) =>
                  ids.length > 0 && (
                    <div key={i} className="neighbors">
                      <small>{i ? "后续任务" : "前置任务"}</small>
                      {ids.map((id) => (
                        <button key={id} onClick={() => locate(id)}>
                          {i ? <ArrowRight /> : <ArrowLeft />}
                          {stepMap.get(id)?.title}
                        </button>
                      ))}
                    </div>
                  ),
              )}
              <details>
                <summary>历史记录</summary>
                {s.events
                  .filter(
                    (e) => e.plan === p.plan_id && e.node && chosen.has(e.node),
                  )
                  .map((e) => (
                    <p key={e.seq}>
                      {status[e.kind]} · {e.message}
                    </p>
                  ))}
              </details>
            </div>
            <div className="composer">
              <textarea
                aria-label="补充要求"
                placeholder="补充要求…"
                value={note}
                onChange={(e) => edit(e.target.value)}
              />
              <div className="copyrow">
                <button className="primary" onClick={() => copy("agent")}>
                  <Copy />
                  复制给 Agent
                </button>
                <button onClick={() => copy("ref")}>复制引用</button>
                <button onClick={() => copy("full")}>复制上下文</button>
              </div>
              {toast && <output role="status">{toast}</output>}
            </div>
          </aside>
        )}
      </div>
    </>
  );
}
