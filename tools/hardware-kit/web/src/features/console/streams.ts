import { useEffect, useRef, useState } from "react";
import type { Job } from "../../shared/model";

export function channel(id: string, kind: string) {
  return new URL(
    "/api/streams/" + id + "/" + kind,
    location.href.replace(/^http/, "ws"),
  ).href;
}
export const protocols = () => ["console.v1", sessionStorage.studio];

type Transport = "WebRTC" | "VNC" | "PNG";
export function useVideo(job: Job, visible: boolean) {
  const host = useRef<HTMLDivElement>(null);
  const [lossless, choose] = useState(false);
  const [transport, set] = useState<Transport>("PNG");
  const [rate, stats] = useState("");
  const id = job.job.id;
  const stream = visible && job.job.phase === "running" && job.streams?.rfb;
  const rtc = stream && !lossless && job.streams?.rtc;
  useEffect(() => {
    const target = host.current;
    if (!target || !stream) {
      set("PNG");
      return;
    }
    set("PNG");
    stats("");
    let disposed = false,
      stop = () => {};
    function fallback() {
      if (disposed) return;
      stop();
      stats("");
      set("PNG");
    }
    async function vnc() {
      if (disposed) return;
      stop();
      stats("");
      try {
        const { default: RFB } = await import("@novnc/novnc");
        if (disposed) return;
        const viewer = new RFB(target!, channel(id, "rfb"), {
          wsProtocols: protocols(),
          shared: true,
        });
        viewer.viewOnly = true;
        viewer.compressionLevel = 1;
        viewer.scaleViewport = true;
        viewer.addEventListener("connect", () => {
          if (!disposed) set("VNC");
        });
        viewer.addEventListener("disconnect", fallback);
        stop = () => {
          viewer.removeEventListener("disconnect", fallback);
          viewer.disconnect();
          target!.replaceChildren();
        };
      } catch {
        fallback();
      }
    }
    if (
      rtc &&
      window.RTCPeerConnection &&
      "requestVideoFrameCallback" in HTMLVideoElement.prototype
    ) {
      try {
        stop = receive(id, target, () => set("WebRTC"), stats, vnc);
      } catch {
        void vnc();
      }
    } else void vnc();
    return () => {
      disposed = true;
      stop();
      target.replaceChildren();
    };
  }, [id, stream, rtc, job.generation]);
  return { host, transport, lossless, choose, rate };
}

function receive(
  id: string,
  host: HTMLElement,
  ready: () => void,
  stats: (text: string) => void,
  failed: () => void,
) {
  const pc = new RTCPeerConnection({ iceServers: [] });
  const socket = new WebSocket(channel(id, "rtc"), protocols());
  const video = document.createElement("video");
  video.muted = true;
  video.playsInline = true;
  video.autoplay = true;
  host.append(video);
  let closed = false,
    first = true,
    frames = 0,
    last = performance.now();
  const fail = () => {
    if (!closed) failed();
  };
  const timer = setInterval(() => {
    if (performance.now() - last > 4500) fail();
  }, 1000);
  function paint(now: number, meta: VideoFrameCallbackMetadata) {
    if (closed) return;
    if (first) {
      first = false;
      ready();
    }
    if (now - last >= 1000) {
      stats(
        Math.round(((meta.presentedFrames - frames) * 1000) / (now - last)) +
          " fps",
      );
      last = now;
      frames = meta.presentedFrames;
    }
    video.requestVideoFrameCallback(paint);
  }
  pc.ontrack = ({ track, receiver }) => {
    if ("jitterBufferTarget" in receiver) receiver.jitterBufferTarget = 0;
    video.srcObject = new MediaStream([track]);
    video.requestVideoFrameCallback(paint);
  };
  pc.onconnectionstatechange = () => {
    if (["failed", "disconnected"].includes(pc.connectionState)) fail();
  };
  socket.onclose = fail;
  socket.onopen = async () => {
    try {
      pc.addTransceiver("video", { direction: "recvonly" });
      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      socket.send(JSON.stringify(offer));
    } catch {
      fail();
    }
  };
  socket.onmessage = async ({ data }) => {
    try {
      await pc.setRemoteDescription(JSON.parse(data));
    } catch {
      fail();
    }
  };
  return () => {
    closed = true;
    clearInterval(timer);
    pc.close();
    socket.close();
    video.srcObject = null;
    video.remove();
  };
}

const controlErrors: Record<string, string> = {
  control_busy: "其他人正在控制，请稍后再接管",
  display_not_ready: "等待画面就绪后再接管",
  control_lost: "控制权已过期，请重新接管",
  display_changed: "画面尺寸已变化，请重新接管",
  input_busy: "输入繁忙，请稍后重试",
  invalid_input: "设备不支持此输入",
  session_ended: "设备已停止",
};

export function openControl(id: string, lost: (reason: string) => void) {
  return new Promise<{ token: string; socket: WebSocket }>(
    (resolve, reject) => {
      const socket = new WebSocket(channel(id, "input"), protocols());
      let claimed = false;
      const timeout = setTimeout(() => end("接管超时，请重试"), 5000);

      function end(reason: string) {
        clearTimeout(timeout);
        socket.onclose = socket.onmessage = null;
        socket.close();
        if (claimed) lost(reason);
        else reject(new Error(reason));
      }

      socket.onopen = () => socket.send(JSON.stringify({ type: "claim" }));
      socket.onmessage = ({ data }) => {
        const { token, error } = JSON.parse(data);
        if (error) return end(controlErrors[error] ?? "输入暂不可用");
        if (token) {
          clearTimeout(timeout);
          claimed = true;
          resolve({ token, socket });
        }
      };
      socket.onclose = () => end("输入连接已断开，请重新接管");
    },
  );
}
