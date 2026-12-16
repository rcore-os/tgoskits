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
  ExternalLink,
} from "lucide-react";
import { status, type Plan, type State } from "./model";
const elk = new ELK({ workerUrl });
const types = {
  step: ({ data }: { data: Record<string, unknown> }) => (
    <div className={"cardnode " + data.status}>
      <Handle type="target" position={Position.Left} />
      <div className="row">
        <i />
        {String(data.tag)}
        <span className="ml-auto">{status[String(data.status)]}</span>
      </div>
      <strong>{String(data.title)}</strong>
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
  const [list, toggle] = useState(false),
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
  const stages = p.stages || [],
    stepMap = new Map(p.steps.map((n) => [n.id, n]));
  const group = (id: string) => {
    const stage = stepMap.get(id)?.stage;
    return stage && collapsed.includes(stage) ? "@" + stage : id;
  };
  const members = p.steps.filter(
    (n) => selected.includes(n.id) || selected.includes("@" + n.stage),
  );
  const related = new Set([
    ...members.flatMap((n) => n.needs),
    ...p.steps
      .filter((n) => n.needs.some((id) => members.some((m) => m.id === id)))
      .map((n) => n.id),
  ]);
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
          if (!Object.keys(positions).length || collapsed.length > 0)
            setTimeout(
              () => view.current?.fitView({ maxZoom: 1, padding: 0.1 }),
              100,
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
      multi
        ? selected.includes(id)
          ? selected.filter((x) => x !== id)
          : [...selected, id]
        : [id],
    );
    edit("");
    say("");
  }
  function locate(id: string) {
    choose(id);
    const pos = positions[group(id)];
    if (pos)
      view.current?.setCenter(pos.x + 110, pos.y + 44, {
        zoom: 1,
        duration: 300,
      });
  }
  const entries = useMemo(
    () =>
      p.steps.filter((n) =>
        (n.title + n.id).toLowerCase().includes(q.toLowerCase()),
      ),
    [q, p],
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
            ...(mode === "full" ? links.map((l) => "运行 " + l.run) : []),
            note ? "我的要求：" + note : "请查看所选任务的最新上下文。",
            ...refs.map(
              (ref) => "cargo xtask hardware context '" + ref + "' --json",
            ),
          ].join("\n");
    navigator.clipboard
      .writeText(text)
      .then(() => say("已复制，可粘贴给 Agent"))
      .catch(() => window.prompt("复制以下内容", text));
  }
  return (
    <>
      <div className="row toolbar">
        <button onClick={() => toggle(!list)}>
          {list ? <Workflow /> : <List />}
          {list ? "流程图" : "列表"}
        </button>
        <input
          placeholder="定位节点…"
          value={q}
          onChange={(e) => search(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && entries.length) {
              locate(entries[0].id);
              search("");
            }
          }}
        />
        {q && (
          <div className="matches">
            {entries.map((n) => (
              <button
                key={n.id}
                onClick={() => {
                  locate(n.id);
                  search("");
                }}
              >
                {n.title}
              </button>
            ))}
          </div>
        )}
        {stages.map((t) => (
          <div className="row stage" key={t.id}>
            <button
              onClick={() =>
                collapse(
                  collapsed.includes(t.id)
                    ? collapsed.filter((id) => id !== t.id)
                    : [...collapsed, t.id],
                )
              }
            >
              {collapsed.includes(t.id) ? <ChevronRight /> : <ChevronDown />}
            </button>
            <button onClick={() => choose("@" + t.id)}>{t.title}</button>
          </div>
        ))}
      </div>
      <div className="diagram">
        <div className="map" style={{ display: list ? "none" : "block" }}>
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
            <MiniMap
              pannable
              zoomable
              nodeColor="#539f98"
              maskColor="#0c142187"
            />
          </ReactFlow>
          <small className="hint">Shift 多选 · 双击展开阶段</small>
        </div>
        {list && (
          <div className="list">
            {entries.map((n) => (
              <button
                key={n.id}
                className={selected.includes(n.id) ? "active" : ""}
                onClick={(e) => choose(n.id, e.shiftKey)}
              >
                <label className={n.status}>{status[n.status]}</label>
                {n.title}
              </button>
            ))}
          </div>
        )}
        {!!selected.length && (
          <aside className="detail">
            <div className="row">
              <small>任务详情 · {members.length}</small>
              <button
                aria-label="关闭详情"
                className="ml-auto"
                onClick={() => set([])}
              >
                <X />
              </button>
            </div>
            {selected
              .filter((id) => id.startsWith("@"))
              .map((id) => (
                <h3 key={id}>
                  {stages.find((t) => t.id === id.slice(1))?.title}
                </h3>
              ))}
            {members.map((n) => (
              <section key={n.id}>
                <label className={n.status}>{status[n.status]}</label>
                <h3>{n.title}</h3>
                <p>{n.message || "尚无进展说明"}</p>
                <small>验收条件</small>
                <p>{n.acceptance}</p>
              </section>
            ))}
            {!!related.size && (
              <>
                <small>相关依赖与后续</small>
                {[...related].map((id) => (
                  <button key={id} onClick={() => locate(id)}>
                    <ChevronRight />
                    {stepMap.get(id)?.title}
                  </button>
                ))}
              </>
            )}
            {links.map((l) => (
              <button key={l.run + l.node} onClick={() => device(l.job)}>
                <ExternalLink />
                查看作业 · {l.job.slice(0, 8)}
              </button>
            ))}
            <textarea
              placeholder="补充给 Agent 的要求（可选）"
              value={note}
              onChange={(e) => edit(e.target.value)}
            />
            <button className="primary w-full" onClick={() => copy("agent")}>
              <Copy />
              复制给 Agent
            </button>
            <div className="row mt-2">
              <button onClick={() => copy("ref")}>复制引用</button>
              <button onClick={() => copy("full")}>复制上下文</button>
            </div>
            <p role="status">{toast}</p>
            <small>最近动态</small>
            {s.events
              .filter(
                (e) =>
                  e.plan === p.plan_id && members.some((n) => n.id === e.node),
              )
              .slice(0, 6)
              .map((e) => (
                <p key={e.seq}>
                  {status[e.kind]} · {e.message}
                </p>
              ))}
          </aside>
        )}
      </div>
    </>
  );
}
