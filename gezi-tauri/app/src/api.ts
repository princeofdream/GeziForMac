//! 前端调用适配层：桌面端走 Tauri `invoke`，Web 端走 `POST /api/<命令名>`。
//!
//! 两边的命令名与参数名保持一致，页面代码只依赖这里，不直接碰 Tauri/HTTP。
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";

export interface DownloadPayload {
  task_id: string;
  state: string;
  downloaded: number;
  total: number;
  speed: number;
  error: string | null;
}

const hasTauri =
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in (window as unknown as Record<string, unknown>);

/// true = 浏览器访问的 Web 模式（无头服务端），false = 桌面端。
export const isWeb = !hasTauri;

export async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (!isWeb) {
    return invoke<T>(cmd, args);
  }
  const res = await fetch(`/api/${cmd}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(args ?? {}),
  });
  const text = await res.text();
  if (!res.ok) {
    throw new Error(text || `HTTP ${res.status}`);
  }
  return (text ? JSON.parse(text) : null) as T;
}

/// 订阅下载进度事件；返回取消订阅函数。
export async function onDownloadEvent(cb: (p: DownloadPayload) => void): Promise<() => void> {
  if (!isWeb) {
    return listen<DownloadPayload>("download-state", (e) => cb(e.payload));
  }
  const es = new EventSource("/api/events");
  es.onmessage = (m) => {
    try {
      cb(JSON.parse(m.data) as DownloadPayload);
    } catch {
      // 坏帧直接跳过，别让一条脏数据打断进度显示
    }
  };
  return () => es.close();
}

/// 选保存目录：桌面端用系统弹窗；Web 端让用户填服务器上的绝对路径。
export async function pickDir(): Promise<string | null> {
  if (!isWeb) {
    const dir = await open({ directory: true });
    if (!dir) return null;
    return Array.isArray(dir) ? dir[0] : dir;
  }
  const key = "gezi.destDir";
  const def = localStorage.getItem(key) ?? "";
  const v = window.prompt("保存目录（服务器上的绝对路径，例如 /data/downloads）", def);
  if (!v) return null;
  localStorage.setItem(key, v);
  return v;
}
