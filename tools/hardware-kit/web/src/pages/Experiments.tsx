import { useState, lazy, Suspense } from "react";
import { Plus } from "lucide-react";
import {
  type Data,
  useData,
  Line,
  Warning,
  Tabs,
  systems,
} from "../features/experiments/forms";
import { Connection } from "../features/experiments/Connection";
import {
  describeExperiment,
  type Experiment as ExperimentData,
  useLaunch,
  useExperiments,
} from "../shared/data";
import { Link, useParams, useNavigate } from "react-router-dom";
const Editor = lazy(() => import("../features/experiments/Editor"));
import { Start } from "../shared/Run";
export default function Experiments() {
  const { id } = useParams(),
    go = useNavigate(),
    launch = useLaunch(),
    { data = [], error } = useExperiments();
  const [target, edit] = useState<Data>(),
    [os, system] = useState("starry"),
    [mode, tab] = useState("list");
  function submit(action: string, p: Data) {
    launch.mutate(
      { action, ...p },
      {
        onSuccess: (r) => {
          if (!r.id) go("/experiments");
        },
      },
    );
  }
  if (target)
    return (
      <div className="bench">
        <Suspense>
          <Editor
            target={target}
            close={() => edit(undefined)}
            done={() => edit(undefined)}
          />
        </Suspense>
      </div>
    );
  return (
    <div className="bench">
      <Line>
        <Tabs
          values={{ list: "我的实验", sources: "项目配置" }}
          value={mode}
          on={(v) => {
            tab(v);
            go("/experiments");
          }}
        />
        <Link
          className="primary"
          to="/experiments/new"
          onClick={() => tab("list")}
        >
          <Plus />
          新建实验
        </Link>
      </Line>
      <Warning text={error?.message ?? launch.error?.message ?? ""} />
      {(mode === "sources" || id === "new") && (
        <Line>
          <Tabs values={systems} value={os} on={system} />
        </Line>
      )}
      {mode === "sources" ? (
        <Sources os={os} edit={edit} />
      ) : (
        <>
          {id === "new" && (
            <section>
              <NewExperiment
                key={os}
                os={os}
                create={(p) => submit("create", p)}
              />
            </section>
          )}
          {data.length === 0 && id !== "new" && (
            <section className="blank">暂无实验</section>
          )}
          {data.map((row) => (
            <Experiment
              key={row.name + id}
              row={row}
              start={submit}
              clone={(p) => submit("clone", p)}
              edit={edit}
            />
          ))}
        </>
      )}
    </div>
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
  const apps = useData(os === "starry" ? "applications" : "");
  const [choice, pick] = useState<string>(),
    [name, write] = useState("");
  const preset = choice ?? rows.find((t) => t.recommended)?.name ?? "";
  const templates = (kind: string) =>
    rows
      .filter((t) => t.kind === kind)
      .map((t) => (
        <option key={t.name} value={t.name}>
          {t.name === "ubuntu-desktop" ? "Ubuntu Desktop" : t.name} ·{" "}
          {t.target.split("-")[0]}
        </option>
      ));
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
          <optgroup label={os === "starry" ? "交互体验" : "QEMU"}>
            {templates("qemu")}
          </optgroup>
          {apps.rows.length > 0 && (
            <optgroup label="应用测试">
              {apps.rows.map((a) => (
                <option
                  key={a.app + a.arch}
                  value={"app:" + a.app + ":" + a.arch}
                >
                  {a.app} · {a.arch}
                </option>
              ))}
            </optgroup>
          )}
          <optgroup label="实体板">{templates("board")}</optgroup>
        </select>
        <input
          placeholder="实验名"
          value={name}
          onChange={(e) => write(e.target.value)}
        />
        <button
          className="primary"
          disabled={!preset || !name}
          onClick={() =>
            create(
              preset.startsWith("app:")
                ? {
                    name,
                    os,
                    app: preset.split(":")[1],
                    arch: preset.split(":")[2],
                  }
                : { name, os, preset },
            )
          }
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
  row: ExperimentData;
  edit: (t: Data) => void;
  start: (a: string, p: Data) => void;
  clone: (v: Data) => void;
}) {
  const { name, kind, os } = row;
  const { id } = useParams();
  const files = useData("files", { name }).rows as unknown as string[];
  const [open, toggle] = useState(id === name),
    [connection, connect] = useState<Data>({});
  return (
    <section>
      <Line>
        <div>
          <b>{name}</b>
          <small>
            {systems[os]} · {describeExperiment(row)}
          </small>
        </div>
        {row.error ? (
          <Warning text={row.error} />
        ) : (
          <>
            <button
              onClick={async () => {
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
            {!row.app && (
              <button onClick={() => start("build", { name })}>构建</button>
            )}
            <Start
              experiment={row}
              params={connection}
              disabled={connection.disabled}
            />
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
