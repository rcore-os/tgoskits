import { useState, lazy, Suspense } from "react";
import { Plus } from "lucide-react";
import {
  type Data,
  useData,
  Line,
  Warning,
} from "../features/experiments/forms";
import { useJobs } from "../shared/data";
import { Link } from "react-router-dom";
const Editor = lazy(() => import("../features/experiments/Editor"));
import { useQueryClient } from "@tanstack/react-query";
export default function Devices() {
  const [target, edit] = useState<Data>(),
    client = useQueryClient(),
    jobs = useJobs();
  return (
    <div className="bench stack">
      {target ? (
        <Suspense>
          <Editor
            target={target}
            close={() => edit(undefined)}
            done={() => {
              edit(undefined);
              client.invalidateQueries({ queryKey: ["local"] });
            }}
          />
        </Suspense>
      ) : (
        <>
          <section>
            <h2>设备会话</h2>
            {jobs.error && <p role="alert">设备服务不可用</p>}
            {jobs.data?.map((j) => (
              <Link key={j.job.id} className="item" to={"/console/" + j.job.id}>
                <b>{j.sequence ? "显示器" : "串口"}</b>
                <code>{j.job.id}</code>
                <small>{j.job.phase}</small>
              </Link>
            ))}
            {!jobs.error && !jobs.data?.length && (
              <p className="blank">暂无会话</p>
            )}
          </section>
          <Local edit={edit} />
        </>
      )}
    </div>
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
