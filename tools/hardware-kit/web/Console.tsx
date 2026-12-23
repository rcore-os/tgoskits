import { useEffect, useRef, useState } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";

export function Console({ id }: { id: string }) {
  const host = useRef<HTMLDivElement>(null);
  const [status, setStatus] = useState("");
  const [attempt, retry] = useState(0);
  useEffect(() => {
    const element = host.current!;
    const term = new Terminal({
      fontSize: 14,
      cursorBlink: true,
      disableStdin: true,
      scrollback: 5000,
      theme: { background: "#101820", foreground: "#e1eaf4" },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(element);
    const resize = new ResizeObserver(() => fit.fit());
    resize.observe(element);
    fit.fit();
    setStatus("正在连接");
    const url = new URL("/api/console/" + id, location.href);
    url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
    const socket = new WebSocket(url, ["console.v1", sessionStorage.studio]);
    socket.binaryType = "arraybuffer";
    let busy = false;
    let replay = true;
    socket.onmessage = ({ data }) => {
      if (data === "busy") {
        busy = true;
        setStatus("另一个页面正在使用终端");
      } else if (replay) {
        // Terminal queries in the initial history must not inject replies into the guest.
        replay = false;
        term.write(new Uint8Array(data), () => {
          if (socket.readyState === WebSocket.OPEN) {
            term.options.disableStdin = false;
            setStatus("");
          }
        });
      } else {
        term.write(new Uint8Array(data));
      }
    };
    socket.onclose = () => {
      term.options.disableStdin = true;
      if (!busy) setStatus("终端连接已断开");
    };
    term.onData((text) => {
      if (socket.readyState !== WebSocket.OPEN || busy) return;
      const bytes = new TextEncoder().encode(text);
      for (let offset = 0; offset < bytes.length; offset += 16384)
        socket.send(bytes.subarray(offset, offset + 16384));
    });
    return () => {
      resize.disconnect();
      socket.onmessage = socket.onclose = null;
      socket.close();
      term.dispose();
    };
  }, [id, attempt]);
  return (
    <section>
      <div className="line">
        <b>Web Shell</b>
        {status && <small role="status">{status}</small>}
        {status && status !== "正在连接" && (
          <button onClick={() => retry(attempt + 1)}>重新连接</button>
        )}
      </div>
      <div ref={host} style={{ height: "clamp(320px, 53vh, 720px)", background: "#101820", padding: 10 }} />
    </section>
  );
}
