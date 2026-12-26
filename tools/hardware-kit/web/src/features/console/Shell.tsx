import { useRef, useEffect, useState } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import "@xterm/xterm/css/xterm.css";
import {
  Copy,
  Clipboard,
  Search,
  Minus,
  Plus,
  Trash2,
  ArrowDownToLine,
  Download,
} from "lucide-react";
import { download } from "../../shared/model";

const roles: Record<string, string> = {
  watch: "旁观",
  paused: "已暂停自动输入",
  control: "正在控制",
  agent: "Agent 控制中",
  busy: "他人控制中",
  offline: "已断开",
  connecting: "连接中",
};

export function Shell({
  id,
  live,
  text,
  visible,
}: {
  id: string;
  live: boolean;
  text: string;
  visible: boolean;
}) {
  const host = useRef<HTMLDivElement>(null),
    session = useRef<ReturnType<typeof terminal> | null>(null);
  const [role, setRole] = useState("connecting"),
    [q, search] = useState(""),
    [attempt, retry] = useState(0),
    [notice, notify] = useState("");
  const own = role === "control";
  useEffect(() => {
    const current = terminal(host.current!, live ? id : undefined, setRole);
    session.current = current;
    return () => {
      current.close();
      session.current = null;
    };
  }, [id, attempt, live]);
  useEffect(() => {
    if (!live) session.current?.show(text);
  }, [text, live, id]);
  useEffect(() => {
    if (!visible) session.current?.send("blur");
  }, [visible]);
  function find() {
    if (q) session.current?.search.findNext(q);
  }
  async function clipboard(paste = false) {
    const view = session.current;
    if (!view) return;
    try {
      if (paste) {
        const value = await navigator.clipboard.readText();
        if (!/[\r\n]/.test(value) || confirm("向设备粘贴多行命令？"))
          view.paste(value);
      } else {
        const selected = view.term.getSelection();
        if (!selected) {
          notify("请先选择文本");
          return;
        }
        await navigator.clipboard.writeText(selected);
      }
      notify("");
    } catch {
      notify("无法访问剪贴板");
    }
  }
  return (
    <div className="shell">
      <div className="tools">
        <span role="status">{live ? roles[role] : "只读"}</span>
        {live &&
          (role === "offline" ? (
            <button onClick={() => retry(attempt + 1)}>重连</button>
          ) : (
            <button
              disabled={role === "busy" || role === "connecting"}
              onClick={() => session.current?.send(own ? "release" : "claim")}
            >
              {own ? "交还控制" : "接管输入"}
            </button>
          ))}
        <input
          type="search"
          aria-label="搜索终端"
          placeholder="查找"
          value={q}
          onKeyDown={(e) => {
            if (e.key === "Enter") find();
          }}
          onChange={(e) => search(e.target.value)}
        />
        <button aria-label="查找下一个" onClick={find}>
          <Search />
        </button>
        <button aria-label="复制选择" onClick={() => clipboard()}>
          <Copy />
        </button>
        {live && (
          <button
            aria-label="粘贴"
            disabled={!own}
            onClick={() => clipboard(true)}
          >
            <Clipboard />
          </button>
        )}
        <button aria-label="减小字号" onClick={() => session.current?.zoom(-1)}>
          <Minus />
        </button>
        <button aria-label="增大字号" onClick={() => session.current?.zoom(1)}>
          <Plus />
        </button>
        <button aria-label="清屏" onClick={() => session.current?.clear()}>
          <Trash2 />
        </button>
        <button
          aria-label="回到底部"
          onClick={() => session.current?.term.scrollToBottom()}
        >
          <ArrowDownToLine />
        </button>
        <button
          aria-label="下载终端记录"
          onClick={() =>
            download(
              id + ".log",
              new Blob([session.current?.contents() ?? text]),
            )
          }
        >
          <Download />
        </button>
        {notice && <button onClick={() => notify("")}>{notice}</button>}
      </div>
      <div className="terminal-host" ref={host} />
    </div>
  );
}

function terminal(
  element: HTMLElement,
  id: string | undefined,
  setRole: (v: string) => void,
) {
  const term = new Terminal({
    fontSize: 14,
    fontFamily: '"SFMono-Regular",Consolas,"Liberation Mono",monospace',
    scrollback: 10000,
    disableStdin: true,
    cursorBlink: false,
    convertEol: !id,
    theme: { background: "#10141c", foreground: "#e7edf6" },
  });
  const fit = new FitAddon(),
    search = new SearchAddon();
  term.loadAddon(fit);
  term.loadAddon(search);
  term.open(element);
  const resize = new ResizeObserver(() => {
    if (element.clientWidth && element.clientHeight) fit.fit();
  });
  resize.observe(element);
  let raw = "",
    control = false,
    replayed = false;
  const ws = id
    ? new WebSocket(
        new URL("/api/console/" + id, location.href.replace(/^http/, "ws")),
        ["console.v1", sessionStorage.studio],
      )
    : undefined;
  function send(msg: string) {
    if (ws?.readyState === WebSocket.OPEN) ws.send(msg);
    if (msg === "blur" || msg === "release") enable(false);
  }
  function enable(value: boolean) {
    control = value;
    term.options.disableStdin = !value;
    term.options.cursorBlink = value;
    if (value) term.focus();
  }
  function write(value: string) {
    if (!control || !replayed || ws?.readyState !== WebSocket.OPEN) return;
    const data = new TextEncoder().encode(value);
    for (let i = 0; i < data.length; i += 16384)
      ws.send(data.subarray(i, i + 16384));
  }
  function blur() {
    if (control) send("blur");
  }
  const decoder = new TextDecoder();
  if (ws) {
    setRole("connecting");
    ws.binaryType = "arraybuffer";
    ws.onmessage = ({ data }) => {
      if (typeof data === "string") {
        enable(data === "control");
        setRole(data);
        if (control && !document.hasFocus()) blur();
        return;
      }
      const bytes = new Uint8Array(data);
      raw = (raw + decoder.decode(bytes, { stream: true })).slice(-512 * 1024);
      term.write(bytes, () => {
        replayed = true;
      });
    };
    ws.onclose = () => {
      enable(false);
      setRole("offline");
    };
    term.onData(write);
    window.addEventListener("blur", blur);
    window.addEventListener("pagehide", blur);
  }
  const heartbeat = ws
    ? setInterval(() => {
        if (control) send("heartbeat");
      }, 1500)
    : undefined;
  return {
    term,
    search,
    send,
    contents: () => raw,
    paste: (v: string) => {
      if (control) term.paste(v);
    },
    clear: () => {
      term.clear();
      term.write("\x1b[2J\x1b[H");
    },
    zoom: (delta: number) => {
      term.options.fontSize = Math.min(
        26,
        Math.max(10, (term.options.fontSize ?? 14) + delta),
      );
      fit.fit();
    },
    show: (next: string) => {
      if (!next.startsWith(raw)) {
        term.reset();
        raw = "";
      }
      term.write(next.slice(raw.length));
      raw = next;
    },
    close: () => {
      blur();
      window.removeEventListener("blur", blur);
      window.removeEventListener("pagehide", blur);
      clearInterval(heartbeat);
      if (ws) {
        ws.onmessage = ws.onclose = null;
        ws.close();
      }
      resize.disconnect();
      term.dispose();
    },
  };
}
