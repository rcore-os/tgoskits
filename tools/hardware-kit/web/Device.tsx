import { useEffect, useRef, useState } from "react";
import { api, download, type Job } from "./model";
export default function Device({ j }: { j: Job }) {
  const ref = useRef<HTMLDivElement>(null),
    latest = useRef(j);
  latest.current = j;
  const [q, search] = useState(""),
    [log, show] = useState("");
  useEffect(() => {
    const root = ref.current!,
      canvas = root.querySelector("canvas")!;
    const $ = (id: string) => root.querySelector<HTMLElement>("#" + id)!;
    const path = (part: string) => "jobs/" + j.job.id + "/" + part;
    let token: string | null = null,
      queue = Promise.resolve(),
      generation = 0,
      seq = -1,
      offset = -1,
      closed = false;
    function input(action: object) {
      const url = path("input"),
        key = token;
      queue = queue
        .then(async () => {
          if (!key) return;
          await api(url, { token: key, ...action });
        })
        .catch((e) => {
          if (key === token) token = null;
          $("notice").textContent = e.message;
        });
      return queue;
    }
    function release() {
      if (token) {
        input({ type: "release" });
        token = null;
      }
    }
    $("take").onclick = async () => {
      if (token) return release();
      try {
        token = (await (await api(path("input"), { type: "claim" })).json())
          .token;
        if (closed || !document.hasFocus()) return release();
        $("screen").focus();
        $("notice").textContent = "";
      } catch {
        $("notice").textContent = "输入暂不可用";
      }
    };
    window.addEventListener("blur", release);
    window.addEventListener("pagehide", release);
    const timer = setInterval(() => {
      if (token) input({ type: "heartbeat" });
    }, 1500);
    for (const type of ["keydown", "keyup"] as const)
      $("screen").addEventListener(type, (e) => {
        if (!token || e.repeat) return;
        const k =
          (
            {
              Enter: "ret",
              Backspace: "backspace",
              ShiftLeft: "shift",
              ControlLeft: "ctrl",
              Escape: "esc",
              Space: "spc",
              NumpadMultiply: "kp_multiply",
              NumpadEnter: "kp_enter",
              Tab: "tab",
              Equal: "equal",
              Minus: "minus",
              Period: "dot",
            } as Record<string, string>
          )[e.code] || e.code.replace(/^(Digit|Key)/, "").toLowerCase();
        if (
          k.length > 1 &&
          ![
            "ret",
            "backspace",
            "shift",
            "ctrl",
            "esc",
            "spc",
            "kp_multiply",
            "kp_enter",
            "tab",
            "equal",
            "minus",
            "dot",
          ].includes(k)
        )
          return;
        e.preventDefault();
        input({ type: "key", key: k, down: type === "keydown" });
      });
    let lastMove = 0,
      lastRead = 0;
    for (const type of ["pointermove", "pointerdown", "pointerup"] as const)
      canvas.addEventListener(type, (e) => {
        if (!token) return;
        e.preventDefault();
        if (type === "pointermove" && performance.now() - lastMove < 45) return;
        lastMove = performance.now();
        if (type === "pointerdown") {
          canvas.setPointerCapture(e.pointerId);
          $("screen").focus();
        }
        const r = canvas.getBoundingClientRect();
        const coord = (v: number, n: number) =>
          Math.min(n - 1, Math.max(0, Math.floor(v * n)));
        input({
          type: "pointer",
          generation,
          x: coord((e.clientX - r.left) / r.width, canvas.width),
          y: coord((e.clientY - r.top) / r.height, canvas.height),
          button:
            type === "pointermove"
              ? null
              : ["left", "middle", "right"][e.button],
          down: type === "pointerdown",
        });
      });
    canvas.onpointercancel = release;
    canvas.oncontextmenu = (e) => e.preventDefault();
    async function refresh() {
      if (closed) return;
      const active = latest.current;
      $("take").textContent = token ? "交还控制" : "接管输入";
      $("mode").textContent = token
        ? "正在控制"
        : active.controlled
          ? "他人控制"
          : "旁观";
      try {
        if (active.sequence && seq !== active.sequence) {
          const bitmap = await createImageBitmap(
            await (await api(path("frame"))).blob(),
          );
          canvas.width = bitmap.width;
          canvas.height = bitmap.height;
          canvas.getContext("2d")!.drawImage(bitmap, 0, 0);
          bitmap.close();
          seq = active.sequence;
          generation = active.generation;
        }
        if (offset !== active.job.bytes || Date.now() - lastRead > 30000) {
          show(
            (active.job.log_truncated ? "[日志尾部]\n" : "") +
              (await (await api(path("uart"))).text()).replace(
                /\x1b\[[0-9;?]*[a-zA-Z]/g,
                "",
              ),
          );
          offset = active.job.bytes;
          lastRead = Date.now();
        }
      } catch {
        release();
      }
      if (!closed) setTimeout(refresh, 220);
    }
    refresh();
    return () => {
      closed = true;
      release();
      clearInterval(timer);
      window.removeEventListener("blur", release);
      window.removeEventListener("pagehide", release);
    };
  }, [j.job.id]);
  return (
    <div ref={ref} className="console">
      <div className="row">
        <span id="mode" />
        <button
          id="take"
          className="primary"
          disabled={!j.ready || !j.sequence}
        />
        <button
          onClick={() =>
            ref.current?.querySelector("#screen")?.requestFullscreen()
          }
        >
          全屏
        </button>
        <button
          onClick={() =>
            confirm("停止当前作业？") && api("jobs/" + j.job.id + "/cancel", {})
          }
        >
          停止
        </button>
        <span id="notice" />
      </div>
      <div id="screen" tabIndex={0}>
        <canvas />
      </div>
      <div className="row">
        <b>串口</b>
        <input
          placeholder="搜索串口"
          value={q}
          onChange={(e) => search(e.target.value)}
        />
        <button onClick={() => download(j.job.id + ".log", new Blob([log]))}>
          下载
        </button>
        {j.intervened ? "有人工干预" : ""}
      </div>
      <pre
        ref={(el) => {
          if (el && !q) el.scrollTop = el.scrollHeight;
        }}
      >
        {log
          .split("\n")
          .filter((x) => x.includes(q))
          .join("\n")}
      </pre>
    </div>
  );
}
