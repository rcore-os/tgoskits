import * as Dialog from "@radix-ui/react-dialog";
import { useState } from "react";
import { FileDown, Paperclip, X, Monitor, ChevronRight } from "lucide-react";
import { api, download, status, type State } from "./model";

type Props = {
  s: State;
  plan: string;
  node: string;
  device: (id: string) => void;
};
export function Evidence({ s, plan, node, device }: Props) {
  const [error, fail] = useState("");
  const [preview, view] = useState<{
    file: State["files"][number];
    blob: Blob;
    text: string;
  }>();
  const files = s.files.filter((f) => f.plan === plan && f.node === node);
  const runs = s.links.filter((f) => f.plan === plan && f.node === node);
  if (!files.length && !runs.length) return null;
  return (
    <div className="proof">
      {runs.map((l) => (
        <button key={l.run} onClick={() => device(l.job)} title={l.run}>
          <Monitor />
          作业 {l.job.slice(0, 8)}
        </button>
      ))}
      {files.map((f) => (
        <button
          key={f.id}
          title={"SHA-256 " + f.digest}
          onClick={async () => {
            try {
              const blob = await (await api("evidence/" + f.id)).blob();
              const hash = Array.from(
                new Uint8Array(
                  await crypto.subtle.digest(
                    "SHA-256",
                    await blob.arrayBuffer(),
                  ),
                ),
                (x) => x.toString(16).padStart(2, "0"),
              ).join("");
              if (hash !== f.digest) throw Error("digest mismatch");
              const bytes = new Uint8Array(
                await blob.slice(0, 65536).arrayBuffer(),
              );
              const text = bytes.includes(0)
                ? Array.from(bytes.slice(0, 256), (v) =>
                    v.toString(16).padStart(2, "0"),
                  ).join(" ")
                : new TextDecoder().decode(bytes);
              view({
                file: f,
                blob,
                text:
                  text +
                  (blob.size > (bytes.includes(0) ? 256 : 65536) ? "\n…" : ""),
              });
              fail("");
            } catch {
              fail("下载或校验失败");
            }
          }}
        >
          <Paperclip />
          {f.name}
          <small>{f.size} B</small>
        </button>
      ))}
      {preview && (
        <Dialog.Root
          open
          onOpenChange={(v) => {
            if (!v) view(undefined);
          }}
        >
          <Dialog.Portal>
            <Dialog.Overlay className="shade" />
            <Dialog.Content className="preview">
              <div className="row">
                <Dialog.Title>{preview.file.name}</Dialog.Title>
                <Dialog.Close className="ml-auto" aria-label="关闭预览">
                  <X />
                </Dialog.Close>
              </div>
              <Dialog.Description>
                {preview.file.size} B · SHA-256 {preview.file.digest}
              </Dialog.Description>
              <pre>{preview.blob.size === 0 ? "空文件" : preview.text}</pre>
              <button
                className="primary"
                onClick={() => download(preview.file.name, preview.blob)}
              >
                <FileDown />
                下载原件
              </button>
            </Dialog.Content>
          </Dialog.Portal>
        </Dialog.Root>
      )}
      {error && <output>{error}</output>}
    </div>
  );
}

export function Reports({
  s,
  open,
  device,
}: {
  s: State;
  open: (p: string, n?: string) => void;
  device: Props["device"];
}) {
  const [error, fail] = useState("");
  return (
    <>
      <div className="row exports">
        {["md", "json", "zip"].map((fmt) => (
          <button
            key={fmt}
            onClick={async () => {
              try {
                download(
                  [
                    s.name,
                    s.workspace.slice(0, 8),
                    "v2",
                    s.events[0]?.seq ?? 0,
                  ].join("-") +
                    "." +
                    fmt,
                  await (await api("export/" + fmt)).blob(),
                );
                fail("");
              } catch {
                fail("导出失败");
              }
            }}
          >
            <FileDown />
            {fmt === "zip" ? "证据包" : fmt.toUpperCase()}
          </button>
        ))}
        {error && <output>{error}</output>}
      </div>
      {s.plans.map((p) => (
        <section key={p.plan_id} className="report">
          <div className="row">
            <h3>{p.plan_id}</h3>
            <small>v{p.revision}</small>
            <span className="ml-auto">
              {p.steps.filter((n) => n.status === "completed").length} /{" "}
              {p.steps.length}
            </span>
          </div>
          {p.steps.map((n) => (
            <details
              key={n.id}
              open={
                ["failed", "blocked", "waiting"].includes(n.status) ||
                s.files.some((f) => f.plan === p.plan_id && f.node === n.id)
              }
            >
              <summary>
                <ChevronRight />
                <label className={n.status}>{status[n.status]}</label>
                <b>{n.title}</b>
                <small>
                  {s.files.filter(
                    (f) => f.plan === p.plan_id && f.node === n.id,
                  ).length +
                    s.links.filter(
                      (l) => l.plan === p.plan_id && l.node === n.id,
                    ).length}{" "}
                  份证据
                </small>
              </summary>
              <div className="criteria">
                <div>
                  <small>验收条件</small>
                  <p>{n.acceptance}</p>
                </div>
                <div>
                  <small>Agent 记录</small>
                  <p>{n.message || "—"}</p>
                </div>
              </div>
              <Evidence s={s} plan={p.plan_id} node={n.id} device={device} />
              <button className="link" onClick={() => open(p.plan_id, n.id)}>
                定位节点
                <ChevronRight />
              </button>
            </details>
          ))}
        </section>
      ))}
    </>
  );
}
