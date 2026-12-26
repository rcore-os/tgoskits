import { lazy, Suspense, useEffect, useState } from "react";
import { Link, NavLink, Routes, Route, useLocation } from "react-router-dom";
import {
  Layers3,
  LayoutGrid,
  FlaskConical,
  SquareTerminal,
  Cpu,
  Workflow,
  History,
  Activity,
  FileCheck2,
  GitBranch,
  Menu,
  PanelLeft,
  TestTubes,
  X,
} from "lucide-react";
import { useStudio, useRuns } from "../shared/data";
import Home, { ActivityPage } from "../pages/Home";
const Experiments = lazy(() => import("../pages/Experiments"));
const Tests = lazy(() => import("../pages/Tests"));
const Devices = lazy(() => import("../pages/Devices"));
const Plans = lazy(() => import("../pages/Plans"));
const Reports = lazy(() => import("../pages/Reports"));
const Console = lazy(() => import("../pages/Console"));
const Runs = lazy(() => import("../pages/Runs"));
const pages = [
  ["/", "总览", LayoutGrid, Home],
  ["/experiments", "实验", FlaskConical, Experiments],
  ["/tests", "测试", TestTubes, Tests],
  ["/console", "控制台", SquareTerminal, Console],
  ["/devices", "设备", Cpu, Devices],
  ["/plans", "开发计划", Workflow, Plans],
  ["/runs", "运行记录", History, Runs],
  ["/activity", "动态", Activity, ActivityPage],
  ["/reports", "验收报告", FileCheck2, Reports],
] as const;
export function Studio() {
  const { data: s, error } = useStudio(),
    { data: runs = [] } = useRuns(),
    location = useLocation();
  const [open, menu] = useState(false),
    [mini, fold] = useState(false);
  const title =
    pages.find(([url]) => url === "/" + location.pathname.split("/")[1])?.[1] ??
    "总览";
  const active = runs.filter((r) => r.active).length;
  useEffect(() => {
    menu(false);
    document.title = title + " · TGOS Studio";
  }, [location, title]);
  if (!s)
    return <div className="welcome">{error?.message ?? "正在读取工作区"}</div>;
  return (
    <div className={"studio " + (mini ? "mini " : "") + (open ? "open" : "")}>
      {open && (
        <button
          className="backdrop"
          aria-label="收起菜单"
          onClick={() => menu(false)}
        />
      )}
      <aside className="rail">
        <div className="brand">
          <Layers3 />
          <b>TGOS Studio</b>
          <button
            className="mobile"
            onClick={() => menu(false)}
            aria-label="关闭"
          >
            <X />
          </button>
        </div>
        <nav>
          {pages.map(([url, label, Icon]) => (
            <NavLink to={url} key={url} title={label} end={url === "/"}>
              <Icon />
              <span>{label}</span>
              {url === "/console" && active > 0 && <em>{active}</em>}
            </NavLink>
          ))}
        </nav>
        <div className="foot">
          <i className={error ? "bad" : ""} />
          <span>{error ? "正在重连" : "已连接"}</span>
          <button
            className="icon"
            aria-label="切换侧栏"
            onClick={() => fold(!mini)}
          >
            <PanelLeft />
          </button>
        </div>
      </aside>
      <main>
        <header>
          <button
            className="mobile icon"
            aria-label="导航"
            onClick={() => menu(true)}
          >
            <Menu />
          </button>
          <h1>{title}</h1>
          <div className="workspace">
            <GitBranch />
            <strong>{s.name}</strong>
            {s.branch && <span>{s.branch}</span>}
          </div>
        </header>
        <div className="page" key={location.pathname.split("/")[1]}>
          <Suspense fallback={<p role="status">载入中…</p>}>
            <Routes>
              {pages.map(([url, , , Page]) => (
                <Route
                  key={url}
                  path={url === "/" ? url : url + "/:id?"}
                  element={<Page s={s} />}
                />
              ))}
              <Route path="*" element={<Link to="/">回到总览</Link>} />
            </Routes>
          </Suspense>
        </div>
      </main>
    </div>
  );
}
