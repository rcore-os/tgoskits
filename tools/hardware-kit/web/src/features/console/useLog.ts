import { useEffect, useState } from "react";
import { call, type Log } from "../../shared/data";
export function useLog(id?: string) {
  const [log, set] = useState<Log>(),
    [error, fail] = useState("");
  useEffect(() => {
    set(undefined);
    fail("");
    if (!id) return;
    const ctl = new AbortController();
    let timer: number,
      offset: number | undefined,
      text = "";
    async function read() {
      try {
        const data = await call<Log>("log", { id, offset }, ctl.signal);
        if (ctl.signal.aborted) return;
        const full = offset !== undefined && data.offset - offset >= 65536;
        offset = data.offset;
        text = (text + data.log).slice(-512 * 1024);
        set({ ...data, log: text });
        fail("");
        if (!data.active && !full) return;
        timer = window.setTimeout(read, full ? 0 : 700);
      } catch (e) {
        if (!ctl.signal.aborted) {
          fail(String(e));
          timer = window.setTimeout(read, 3000);
        }
      }
    }
    read();
    return () => {
      ctl.abort();
      clearTimeout(timer);
    };
  }, [id]);
  return { log: log?.id === id ? log : undefined, error };
}
