import { useEffect, useRef, useState } from "react";
import { api, type Job } from "../../shared/model";
import { coordinates, keyName } from "./input";

import { useVideo, openControl } from "./streams";
type Input =
  | { type: "key"; key: string; down: boolean }
  | {
      type: "pointer";
      generation: number;
      x: number;
      y: number;
      button: string | null;
      down: boolean;
    }
  | { type: "release" | "heartbeat" };

export default function Display({ j, visible }: { j: Job; visible: boolean }) {
  const canvas = useRef<HTMLCanvasElement>(null),
    [native, scale] = useState(false);
  const video = useVideo(j, visible);
  const streaming = video.transport !== "PNG";
  const frame = useFrame(canvas, j, visible && !streaming);
  const [width, height] = j.size ?? [0, 0];
  const control = useInput(
    j.job.id,
    visible && j.ready && !!j.sequence && (streaming || !frame.error),
    !!j.streams?.input,
  );

  function key(event: React.KeyboardEvent) {
    const key = keyName(event.code);
    if (!control.owned || !key) return;
    event.preventDefault();
    if (!event.repeat)
      control.send({ type: "key", key, down: event.type === "keydown" });
  }
  function pointer(
    event:
      | React.PointerEvent<HTMLCanvasElement>
      | React.WheelEvent<HTMLCanvasElement>,
  ) {
    if (!control.owned) return;
    event.preventDefault();
    const target = event.currentTarget;
    if (event.type === "pointerdown" && "pointerId" in event) {
      target.setPointerCapture(event.pointerId);
      target.focus();
    }
    const wheel = "deltaY" in event;
    const button = wheel
      ? event.deltaY < 0
        ? "wheel-up"
        : "wheel-down"
      : event.type === "pointermove"
        ? null
        : ["left", "middle", "right"][event.button];
    const position = coordinates(event, target.getBoundingClientRect(), target);
    if (button === undefined || !position) return;
    const action: Input = {
      type: "pointer",
      generation: streaming ? j.generation : frame.generation.current,
      ...position,
      button,
      down: wheel || event.type === "pointerdown",
    };
    control.send(action);
    if (wheel) control.send({ ...action, down: false });
  }
  return (
    <div className="display">
      <div className="tools">
        <span>
          {control.owned ? "正在控制" : j.controlled ? "他人控制" : "旁观"}
        </span>
        <button
          disabled={
            !j.ready ||
            !j.sequence ||
            control.pending ||
            (!streaming && !!frame.error)
          }
          onClick={async () => {
            if (control.owned) control.release();
            else if (await control.claim()) canvas.current?.focus();
          }}
        >
          {control.owned ? "交还控制" : "接管输入"}
        </button>
        <button onClick={() => scale(!native)}>
          {native ? "适应窗口" : "原始大小"}
        </button>
        {j.streams?.rtc && (
          <div className="quality" role="group" aria-label="画面传输">
            <button
              aria-pressed={!video.lossless}
              onClick={() => video.choose(false)}
            >
              自动
            </button>
            <button
              aria-pressed={video.lossless}
              onClick={() => video.choose(true)}
            >
              无损
            </button>
          </div>
        )}
        <small>
          {video.transport} {video.rate}
        </small>
        <span role="status">
          {control.error || (!streaming && frame.error)}
        </span>
      </div>
      <div id="screen" className={native ? "native" : ""}>
        <div
          className={streaming ? "surface live" : "surface"}
          style={
            streaming
              ? {
                  aspectRatio: width + "/" + height,
                  width: native
                    ? width
                    : "min(100cqw, " + (100 * width) / height + "cqh)",
                }
              : undefined
          }
        >
          <div className="remote" ref={video.host} />
          <canvas
            width={streaming ? width : undefined}
            height={streaming ? height : undefined}
            ref={canvas}
            tabIndex={0}
            aria-label="设备显示器"
            onKeyDown={key}
            onKeyUp={key}
            onPointerDown={pointer}
            onPointerMove={pointer}
            onPointerUp={pointer}
            onPointerCancel={control.release}
            onWheel={pointer}
            onContextMenu={(e) => e.preventDefault()}
          />
        </div>
      </div>
    </div>
  );
}

function useFrame(
  ref: React.RefObject<HTMLCanvasElement | null>,
  job: Job,
  visible: boolean,
) {
  const generation = useRef(0),
    latest = useRef(job),
    [error, fail] = useState("");
  latest.current = job;
  useEffect(() => {
    if (!visible) return;
    const ctl = new AbortController();
    let timer: number,
      sequence = -1;
    async function paint() {
      const { job, sequence: next, generation: version } = latest.current;
      try {
        if (next && next !== sequence) {
          const response = await api(
            "jobs/" + job.id + "/frame",
            undefined,
            ctl.signal,
          );
          const image = await createImageBitmap(await response.blob());
          const canvas = ref.current;
          if (canvas && !ctl.signal.aborted) {
            canvas.width = image.width;
            canvas.height = image.height;
            canvas.getContext("2d")?.drawImage(image, 0, 0);
            generation.current = version;
            sequence = next;
            fail("");
          }
          image.close();
        }
      } catch {
        if (!ctl.signal.aborted) fail("画面连接中断");
      }
      if (!ctl.signal.aborted) timer = window.setTimeout(paint, 180);
    }
    paint();
    return () => {
      ctl.abort();
      clearTimeout(timer);
    };
  }, [ref, job.job.id, visible]);
  return { generation, error };
}

function useInput(id: string, enabled: boolean, stream: boolean) {
  const link = useRef<WebSocket | null>(null);
  const move = useRef<Input | null>(null),
    raf = useRef(0);
  function flush() {
    cancelAnimationFrame(raf.current);
    raf.current = 0;
    if (move.current) transmit(move.current);
    move.current = null;
  }
  function flushMove() {
    if ((link.current?.bufferedAmount ?? 0) > 4096) {
      raf.current = requestAnimationFrame(flushMove);
      return;
    }
    flush();
  }
  function send(action: Input) {
    if (action.type === "pointer" && !action.button) {
      move.current = action;
      if (!raf.current) raf.current = requestAnimationFrame(flushMove);
      return;
    }
    flush();
    transmit(action);
  }
  const [owned, setOwned] = useState(false),
    [pending, wait] = useState(false),
    [error, fail] = useState("");
  const token = useRef<string | null>(null),
    queue = useRef(Promise.resolve()),
    epoch = useRef(0);
  const path = "jobs/" + id + "/input";
  function transmit(action: Input) {
    const key = token.current;
    if (!key) return;
    if (link.current) {
      const socket = link.current;
      if (socket.readyState === WebSocket.OPEN)
        socket.send(JSON.stringify({ token: key, ...action }));
      if (action.type === "release") {
        link.current = null;
        socket.close();
      }
      return;
    }
    queue.current = queue.current
      .then(async () => {
        if (key === token.current || action.type === "release")
          await api(path, { token: key, ...action });
      })
      .catch((e) => {
        if (token.current === key) {
          token.current = null;
          setOwned(false);
          fail(e.message);
        }
      });
  }
  function release() {
    epoch.current++;
    send({ type: "release" });
    token.current = null;
    setOwned(false);
  }
  async function claim() {
    const stamp = ++epoch.current;
    wait(true);
    try {
      await queue.current;
      if (stamp !== epoch.current) return false;
      const connection = stream
        ? await openControl(id, (reason) => {
            if (stamp === epoch.current) {
              link.current = null;
              token.current = null;
              setOwned(false);
              fail(reason);
            }
          })
        : null;
      const key =
        connection?.token ??
        (await (await api(path, { type: "claim" })).json()).token;
      if (stamp !== epoch.current || !document.hasFocus()) {
        if (connection) connection.socket.close();
        else await api(path, { token: key, type: "release" });
        return false;
      }
      link.current = connection?.socket ?? null;
      token.current = key;
      setOwned(true);
      fail("");
      return true;
    } catch (error) {
      if (stamp === epoch.current)
        fail(stream && error instanceof Error ? error.message : "输入暂不可用");
      return false;
    } finally {
      wait(false);
    }
  }
  useEffect(() => {
    if (!enabled) return;
    window.addEventListener("blur", release);
    window.addEventListener("pagehide", release);
    const timer = setInterval(() => send({ type: "heartbeat" }), 1500);
    return () => {
      clearInterval(timer);
      window.removeEventListener("blur", release);
      window.removeEventListener("pagehide", release);
      release();
    };
  }, [enabled, id]);
  return { owned, pending, error, send, claim, release };
}
