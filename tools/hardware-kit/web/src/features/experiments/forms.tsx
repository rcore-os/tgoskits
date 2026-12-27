import { useQuery } from "@tanstack/react-query";
import { call as request } from "../../shared/data";
import "./forms.css";
export type Data = Record<string, any>;
export const call = <T = any,>(action: string, params: Data = {}) =>
  request<T>(action, params);
export function useData(action: string, params: Data = {}) {
  const { data, error } = useQuery({
    queryKey: [action, params],
    enabled: !!action,
    queryFn: ({ signal }) => request<Data[]>(action, params, signal),
  });
  return { rows: data ?? [], error: error?.message ?? "" };
}
export const systems: Record<string, string> = {
  arceos: "ArceOS",
  starry: "StarryOS",
  axvisor: "Axvisor",
};
export function Line({ children }: { children: React.ReactNode }) {
  return <div className="benchline">{children}</div>;
}
export function Warning({ text }: { text: string }) {
  return text ? <div role="alert">{text}</div> : null;
}
export function Tabs({
  values,
  value,
  on,
}: {
  values: Record<string, string>;
  value: string;
  on: (v: string) => void;
}) {
  return (
    <div className="benchTabs">
      {Object.entries(values).map(([id, title]) => (
        <button key={id} aria-pressed={value === id} onClick={() => on(id)}>
          {title}
        </button>
      ))}
    </div>
  );
}
