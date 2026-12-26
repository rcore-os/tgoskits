import { useEffect, useRef, useState } from "react";
import { api } from "../../shared/model";

export function Capture({ id, visible }: { id: string; visible: boolean }) {
  const ref = useRef<HTMLCanvasElement>(null);
  const [native, scale] = useState(false),
    [failed, fail] = useState(false);
  useEffect(() => {
    if (!visible) return;
    const ctl = new AbortController();
    let timer: number;
    async function draw() {
      try {
        const response = await api("display/" + id, undefined, ctl.signal);
        const frame = await createImageBitmap(await response.blob());
        const canvas = ref.current;
        if (canvas && !ctl.signal.aborted) {
          canvas.width = frame.width;
          canvas.height = frame.height;
          canvas.getContext("2d")?.drawImage(frame, 0, 0);
          fail(false);
        }
        frame.close();
      } catch {
        if (!ctl.signal.aborted) fail(true);
      }
      if (!ctl.signal.aborted) timer = window.setTimeout(draw, 125);
    }
    draw();
    return () => {
      ctl.abort();
      clearTimeout(timer);
    };
  }, [id, visible]);
  return (
    <div className="display">
      <div className="tools">
        <span>{failed ? "视频信号中断" : "只读"}</span>
        <button onClick={() => scale(!native)}>
          {native ? "适应窗口" : "原始大小"}
        </button>
      </div>
      <div id="screen" className={native ? "native" : ""}>
        <canvas ref={ref} />
      </div>
    </div>
  );
}
