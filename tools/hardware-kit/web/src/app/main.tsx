import { createRoot } from "react-dom/client";
import { useState, useEffect } from "react";
import { BrowserRouter } from "react-router-dom";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { Command } from "lucide-react";
import { Studio } from "./Studio";
import "./theme.css";

const client = new QueryClient({
  defaultOptions: {
    queries: { retry: 1, staleTime: 1000 },
    mutations: { retry: false },
  },
});
createRoot(document.getElementById("root")!).render(<Entry />);

function Entry() {
  const [phase, set] = useState("正在连接");
  useEffect(() => {
    const close = () => {
      client.clear();
      set("连接已过期");
    };
    window.addEventListener("unpaired", close);
    pair()
      .then(() => set("ready"))
      .catch((e) => set(e.message));
    return () => window.removeEventListener("unpaired", close);
  }, []);
  if (phase !== "ready")
    return (
      <div className="welcome">
        <Command />
        <h1>TGOS Studio</h1>
        <p role="status">{phase}</p>
      </div>
    );
  return (
    <QueryClientProvider client={client}>
      <BrowserRouter>
        <Studio />
      </BrowserRouter>
    </QueryClientProvider>
  );
}

async function pair() {
  const ticket = new URLSearchParams(location.hash.slice(1)).get("pair");
  if (ticket) {
    history.replaceState(null, "", location.pathname + location.search);
    const res = await fetch("/api/pair", { method: "POST", body: ticket });
    if (!res.ok) throw Error("链接已失效，请重新执行连接命令");
    sessionStorage.studio = await res.json();
  }
  if (!sessionStorage.studio) throw Error("请使用 Studio 连接命令打开");
}
