<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { call, isWeb, onDownloadEvent, pickDir } from "./api";

interface PanFileEntry {
  fid: string;
  name: string;
  size: number;
  is_dir: boolean;
  token: string;
}
interface PreparedLink {
  url: string;
  name: string;
  size: number;
  fid: string;
  saved_fid: string;
}
interface SessionStatus {
  logged_in: boolean;
  message: string;
}
interface HistoryItem {
  name: string;
  size: number;
  downloaded: number;
  state: string;
  dest_dir: string;
  dest_path: string;
  fid: string;
  token: string;
  pwd_id: string;
  stoken: string;
  saved_fid: string;
  avg_speed: number;
  time: number;
}
interface ParseHistoryItem {
  input: string;
  passcode: string;
  time: number;
}

type Tab = "share" | "mine";

const tab = ref<Tab>("share");

// ---- 登录态（Cookie 全在后端，前端不碰） ----
const loggedIn = ref(false);
const sessionMsg = ref(isWeb ? "Web 模式：请粘贴 Cookie 登录" : "未登录");
const loginPending = ref(false);
const manualCookie = ref("");
/// Web 模式下没有内嵌登录窗口，直接展开 Cookie 输入框。
const showManual = ref(isWeb);

// ---- 扫码登录 ----
const qrOpen = ref(false);
const qrSvg = ref("");
const qrToken = ref("");
const qrStage = ref("waiting");
const qrMessage = ref("");
let qrTimer: number | undefined;

// ---- 目录浏览（Web 端选下载目录） ----
const dirOpen = ref(false);
const dirPath = ref("");
const dirParent = ref<string | null>(null);
const dirItems = ref<{ name: string; path: string }[]>([]);
let dirResolve: ((v: string | null) => void) | null = null;

// ---- 分享视图 ----
const shareInput = ref("");
const passcode = ref("");
const files = ref<PanFileEntry[]>([]);
const pwdId = ref("");
const stoken = ref("");
const shareStack = ref<{ fid: string; name: string }[]>([]);

// ---- 我的网盘视图 ----
const myFiles = ref<PanFileEntry[]>([]);
const myStack = ref<{ fid: string; name: string }[]>([{ fid: "0", name: "我的网盘" }]);

const status = ref("");
const progress = ref<{ downloaded: number; total: number }>({ downloaded: 0, total: 0 });
/// 瞬时传输速度（字节/秒），0 表示当前没有速度可报。
const speed = ref(0);
/// 最近一次收到速度上报的时间，用来在断流时把速度归零。
let lastSpeedAt = 0;
const busy = ref(false);
const currentName = ref("");
type DlState = "idle" | "starting" | "downloading" | "paused" | "done" | "error" | "cancelled";
const dlState = ref<DlState>("idle");
const dlError = ref("");
const taskId = ref<string | null>(null);

interface DlParams {
  url: string;
  name: string;
  size: number;
  fid: string;
  token: string;
  savedFid: string;
  pwdId: string;
  stoken: string;
  destDir: string;
}
const taskParams = ref<DlParams | null>(null);
const history = ref<HistoryItem[]>([]);
const parseHistory = ref<ParseHistoryItem[]>([]);

function canStart(): boolean {
  return dlState.value !== "downloading" && dlState.value !== "paused";
}

const percent = computed(() =>
  progress.value.total > 0
    ? Math.min(100, Math.floor((progress.value.downloaded / progress.value.total) * 100))
    : 0
);

function fmtSize(n: number): string {
  if (n <= 0) return "-";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  let v = n;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}

/// 速度格式化：B/s、KB/s、MB/s、GB/s。
function fmtSpeed(n: number): string {
  if (!n || n <= 0) return "";
  return `${fmtSize(n)}/s`;
}

async function refreshHistory() {
  try {
    history.value = await call<HistoryItem[]>("load_history");
  } catch (e) {
    console.error("[history]", e);
  }
}

async function refreshParseHistory() {
  try {
    parseHistory.value = await call<ParseHistoryItem[]>("load_parse_history");
  } catch (e) {
    console.error("[parse-history]", e);
  }
}

// ---------------- 登录 ----------------

async function refreshSession() {
  try {
    const s = await call<SessionStatus>("session_status");
    loggedIn.value = s.logged_in;
    sessionMsg.value = s.message;
  } catch (e) {
    loggedIn.value = false;
    sessionMsg.value = "未登录";
    console.error("[session]", e);
  }
}

async function doLogin() {
  loginPending.value = true;
  sessionMsg.value = "请在弹出窗口里扫码或登录，完成后回到这里点「我已登录」";
  try {
    await call("login_open");
  } catch (e) {
    loginPending.value = false;
    sessionMsg.value = "打开登录窗口失败: " + e;
  }
}

async function confirmLogin() {
  status.value = "正在读取登录态...";
  try {
    const s = await call<SessionStatus>("login_capture");
    loggedIn.value = s.logged_in;
    sessionMsg.value = s.message;
    loginPending.value = false;
    status.value = "登录成功";
    await loadMy("0");
  } catch (e) {
    sessionMsg.value = String(e);
    status.value = "";
  }
}

async function cancelLogin() {
  loginPending.value = false;
  try {
    await call("login_close");
  } catch {
    /* 忽略 */
  }
}

async function doLogout() {
  try {
    await call("logout");
  } catch (e) {
    console.error("[logout]", e);
  }
  loggedIn.value = false;
  loginPending.value = false;
  sessionMsg.value = "已退出登录";
  files.value = [];
  myFiles.value = [];
  shareStack.value = [];
  myStack.value = [{ fid: "0", name: "我的网盘" }];
  status.value = "";
}

async function saveManualCookie() {
  if (!manualCookie.value.trim()) return;
  status.value = "校验 Cookie...";
  try {
    const s = await call<SessionStatus>("set_cookie", { cookie: manualCookie.value });
    loggedIn.value = s.logged_in;
    sessionMsg.value = s.message;
    manualCookie.value = "";
    showManual.value = false;
    status.value = "登录态已保存";
    await loadMy("0");
  } catch (e) {
    status.value = "Cookie 无效: " + e;
  }
}

// ---------------- 扫码登录 ----------------

function svgDataUrl(svg: string): string {
  return "data:image/svg+xml;charset=utf-8," + encodeURIComponent(svg);
}

function stopQrPoll() {
  if (qrTimer) {
    clearInterval(qrTimer);
    qrTimer = undefined;
  }
}

async function doQrLogin() {
  stopQrPoll();
  qrOpen.value = true;
  qrSvg.value = "";
  qrToken.value = "";
  qrStage.value = "waiting";
  qrMessage.value = "正在获取二维码...";
  try {
    const r = await call<{ token: string; qr_url: string; svg: string }>("qr_create");
    qrToken.value = r.token;
    qrSvg.value = svgDataUrl(r.svg);
    qrMessage.value = "用夸克 App 扫描二维码";
    qrTimer = window.setInterval(pollQr, 2000);
  } catch (e) {
    qrStage.value = "expired";
    qrMessage.value = String(e);
  }
}

async function pollQr() {
  if (!qrToken.value) return;
  try {
    const st = await call<{ stage: string; message: string; logged_in: boolean }>("qr_poll", {
      token: qrToken.value,
    });
    qrStage.value = st.stage;
    if (st.logged_in) {
      stopQrPoll();
      loggedIn.value = true;
      sessionMsg.value = st.message || "登录成功";
      qrMessage.value = "登录成功";
      qrOpen.value = false;
      loginPending.value = false;
      await refreshSession();
      await loadMy("0");
      return;
    }
    switch (st.stage) {
      case "waiting":
        qrMessage.value = "等待扫码...";
        break;
      case "scanned":
        qrMessage.value = "已扫码，请在手机上确认";
        break;
      case "expired":
        qrMessage.value = "二维码已失效，请刷新";
        stopQrPoll();
        break;
      default:
        qrMessage.value = st.message || "";
    }
  } catch (e) {
    qrMessage.value = String(e);
  }
}

function closeQr() {
  stopQrPoll();
  qrOpen.value = false;
}

// ---------------- 目录浏览 ----------------

async function browseTo(path: string) {
  try {
    const r = await call<{
      path: string;
      parent: string | null;
      dirs: { name: string; path: string }[];
    }>("browse_dir", { path });
    dirPath.value = r.path;
    dirParent.value = r.parent;
    dirItems.value = r.dirs;
  } catch (e) {
    status.value = "浏览目录失败: " + e;
  }
}

function openDirPicker(): Promise<string | null> {
  dirOpen.value = true;
  browseTo(localStorage.getItem("gezi.destDir") ?? "");
  return new Promise((resolve) => {
    dirResolve = resolve;
  });
}

function confirmDirPick() {
  localStorage.setItem("gezi.destDir", dirPath.value);
  dirOpen.value = false;
  dirResolve?.(dirPath.value);
  dirResolve = null;
}

function cancelDirPick() {
  dirOpen.value = false;
  dirResolve?.(null);
  dirResolve = null;
}

// ---------------- 分享 ----------------

async function parseShare() {
  if (!loggedIn.value) {
    status.value = "请先登录夸克账号";
    return;
  }
  busy.value = true;
  status.value = "解析中...";
  try {
    const r = await call<{
      pwd_id: string;
      stoken: string;
      pdir: string;
      files: PanFileEntry[];
    }>("parse_share", {
      input: shareInput.value,
      passcode: passcode.value,
    });
    pwdId.value = r.pwd_id;
    stoken.value = r.stoken;
    shareStack.value = [{ fid: r.pdir || "0", name: "分享目录" }];
    files.value = r.files;
    const dirCount = r.files.filter((f) => f.is_dir).length;
    status.value = `解析到 ${r.files.length} 个条目（目录 ${dirCount}，文件 ${
      r.files.length - dirCount
    }）`;
    refreshParseHistory();
  } catch (e) {
    console.error("[parse]", e);
    status.value = "解析失败: " + e;
    files.value = [];
  } finally {
    busy.value = false;
  }
}

async function openShareDir(f: PanFileEntry) {
  if (!f.is_dir || busy.value) return;
  busy.value = true;
  status.value = "读取目录...";
  try {
    const items = await call<PanFileEntry[]>("list_share_dir", {
      pwdId: pwdId.value,
      stoken: stoken.value,
      pdirFid: f.fid,
    });
    shareStack.value = [...shareStack.value, { fid: f.fid, name: f.name }];
    files.value = items;
    status.value = `目录「${f.name}」：${items.length} 项`;
  } catch (e) {
    console.error("[openShareDir]", e);
    status.value = "读取目录失败: " + e;
  } finally {
    busy.value = false;
  }
}

async function shareUp() {
  if (shareStack.value.length <= 1 || busy.value) return;
  const stack = shareStack.value.slice(0, -1);
  const target = stack[stack.length - 1].fid;
  busy.value = true;
  try {
    const items = await call<PanFileEntry[]>("list_share_dir", {
      pwdId: pwdId.value,
      stoken: stoken.value,
      pdirFid: target,
    });
    shareStack.value = stack;
    files.value = items;
    status.value = `目录：${items.length} 项`;
  } catch (e) {
    status.value = "返回失败: " + e;
  } finally {
    busy.value = false;
  }
}

// ---------------- 我的网盘 ----------------

async function loadMy(fid: string) {
  if (!loggedIn.value) return;
  busy.value = true;
  try {
    const items = await call<PanFileEntry[]>("list_my_drive", { pdirFid: fid });
    myFiles.value = items;
    status.value = `我的网盘：${items.length} 项`;
  } catch (e) {
    console.error("[loadMy]", e);
    status.value = "读取网盘失败: " + e;
  } finally {
    busy.value = false;
  }
}

async function openMyDir(f: PanFileEntry) {
  if (!f.is_dir || busy.value) return;
  busy.value = true;
  try {
    const items = await call<PanFileEntry[]>("list_my_drive", { pdirFid: f.fid });
    myStack.value = [...myStack.value, { fid: f.fid, name: f.name }];
    myFiles.value = items;
    status.value = `目录「${f.name}」：${items.length} 项`;
  } catch (e) {
    status.value = "读取目录失败: " + e;
  } finally {
    busy.value = false;
  }
}

async function myUp() {
  if (myStack.value.length <= 1 || busy.value) return;
  const stack = myStack.value.slice(0, -1);
  const target = stack[stack.length - 1].fid;
  busy.value = true;
  try {
    const items = await call<PanFileEntry[]>("list_my_drive", { pdirFid: target });
    myStack.value = stack;
    myFiles.value = items;
    status.value = `目录：${items.length} 项`;
  } catch (e) {
    status.value = "返回失败: " + e;
  } finally {
    busy.value = false;
  }
}

async function deleteMyFile(f: PanFileEntry) {
  if (busy.value) return;
  busy.value = true;
  try {
    await call("delete_my_files", { fids: [f.fid] });
    status.value = `已删除「${f.name}」`;
    await loadMy(myStack.value[myStack.value.length - 1].fid);
  } catch (e) {
    status.value = "删除失败: " + e;
  } finally {
    busy.value = false;
  }
}

async function cleanupTemp() {
  if (busy.value) return;
  busy.value = true;
  status.value = "清理临时转存...";
  try {
    const n = await call<number>("cleanup_temp");
    status.value = n > 0 ? `已清理 ${n} 个临时文件` : "临时目录已经是空的";
  } catch (e) {
    status.value = "清理失败: " + e;
  } finally {
    busy.value = false;
  }
}

function switchTab(t: Tab) {
  tab.value = t;
  if (t === "mine" && loggedIn.value && !myFiles.value.length) {
    loadMy(myStack.value[myStack.value.length - 1].fid);
  }
}

// ---------------- 下载 ----------------

async function pickDestDir(): Promise<string | null> {
  // 桌面端用系统弹窗；Web 端用服务端目录浏览（浏览器拿不到本机路径）。
  if (!isWeb) return pickDir();
  return await openDirPicker();
}

async function startDownload(
  p: PreparedLink,
  destDir: string,
  ctx: { token?: string; pwdId?: string; stoken?: string }
) {
  const name = p.name || p.fid;
  const params: DlParams = {
    url: p.url,
    name,
    size: p.size,
    fid: p.fid,
    token: ctx.token ?? "",
    savedFid: p.saved_fid,
    pwdId: ctx.pwdId ?? "",
    stoken: ctx.stoken ?? "",
    destDir,
  };
  taskParams.value = params;
  currentName.value = name;
  dlState.value = "starting";
  dlError.value = "";
  speed.value = 0;
  progress.value = { downloaded: 0, total: p.size };
  taskId.value = null;
  const id = await call<string>("start_download", {
    url: params.url,
    name: params.name,
    size: params.size,
    fid: params.fid,
    token: params.token,
    savedFid: params.savedFid,
    pwdId: params.pwdId,
    stoken: params.stoken,
    destDir: params.destDir,
  });
  taskId.value = id;
  dlState.value = "downloading";
  status.value = "下载中...";
}

async function downloadShareFile(f: PanFileEntry) {
  if (f.is_dir || busy.value) return;
  if (!canStart()) {
    status.value = "已有下载进行中，请先完成或取消";
    return;
  }
  const destDir = await pickDestDir();
  if (!destDir) return;
  busy.value = true;
  try {
    status.value = "准备下载（转存到临时目录 → 取链）...";
    const p = await call<PreparedLink>("prepare_share_download", {
      pwdId: pwdId.value,
      stoken: stoken.value,
      fid: f.fid,
      token: f.token,
      name: f.name,
      size: f.size,
      transfer: true,
    });
    await startDownload(p, destDir, {
      token: f.token,
      pwdId: pwdId.value,
      stoken: stoken.value,
    });
  } catch (e) {
    console.error("[downloadShare]", e);
    status.value = "下载失败: " + e;
    dlState.value = "error";
    dlError.value = String(e);
  } finally {
    busy.value = false;
  }
}

async function downloadMyFile(f: PanFileEntry) {
  if (f.is_dir || busy.value) return;
  if (!canStart()) {
    status.value = "已有下载进行中，请先完成或取消";
    return;
  }
  const destDir = await pickDestDir();
  if (!destDir) return;
  busy.value = true;
  try {
    status.value = "获取直链...";
    const p = await call<PreparedLink>("prepare_my_download", {
      fid: f.fid,
      name: f.name,
      size: f.size,
    });
    await startDownload(p, destDir, {});
  } catch (e) {
    console.error("[downloadMine]", e);
    status.value = "下载失败: " + e;
    dlState.value = "error";
    dlError.value = String(e);
  } finally {
    busy.value = false;
  }
}

async function pauseDownload() {
  if (!taskId.value) return;
  try {
    await call("pause_download", { taskId: taskId.value });
    status.value = "暂停中...";
  } catch (e) {
    status.value = "暂停失败: " + e;
  }
}

/// 刷新直链后用同一断点续传（应对 406/412/直链过期）。
async function restartWithFreshLink() {
  const p = taskParams.value;
  if (!p) return;
  if (dlState.value === "downloading" || dlState.value === "starting") return;
  busy.value = true;
  dlState.value = "starting";
  dlError.value = "";
  status.value = "刷新直链...";
  try {
    const fresh = p.savedFid
      ? await call<PreparedLink>("prepare_my_download", {
          fid: p.savedFid,
          name: p.name,
          size: p.size,
        })
      : await call<PreparedLink>("prepare_share_download", {
          pwdId: p.pwdId,
          stoken: p.stoken,
          fid: p.fid,
          token: p.token,
          name: p.name,
          size: p.size,
          transfer: false,
        });
    await startDownload(fresh, p.destDir, {
      token: p.token,
      pwdId: p.pwdId,
      stoken: p.stoken,
    });
  } catch (e) {
    console.error("[retry]", e);
    status.value = "重试失败: " + e;
    dlState.value = "error";
    dlError.value = String(e);
  } finally {
    busy.value = false;
  }
}

async function resumeDownload() {
  await restartWithFreshLink();
}

async function cancelDownload() {
  // 活动任务：请求取消（后台会删文件与临时转存）。已结束/失败：直接清理半成品。
  if (taskId.value) {
    try {
      await call("cancel_download", { taskId: taskId.value });
      return;
    } catch {
      // 任务可能已结束，落到 discard
    }
  }
  const p = taskParams.value;
  if (p) {
    try {
      await call("discard_download", {
        destDir: p.destDir,
        name: p.name,
        savedFid: p.savedFid,
      });
    } catch (e) {
      console.error("[discard]", e);
    }
  }
  dlState.value = "cancelled";
  status.value = "已取消";
  speed.value = 0;
  progress.value = { downloaded: 0, total: 0 };
  taskId.value = null;
}

function useParseHistory(h: ParseHistoryItem) {
  shareInput.value = h.input;
  passcode.value = h.passcode;
  status.value = "已填入历史分享，点「解析分享」";
}

/// 从下载历史续传：有转存 fid 就按自己的网盘取链，否则回退分享取链。
async function resumeFromHistory(h: HistoryItem) {
  if (!loggedIn.value) {
    status.value = "续传需要先登录";
    return;
  }
  if (!canStart()) {
    status.value = "已有下载进行中，请先完成或取消";
    return;
  }
  busy.value = true;
  status.value = "刷新直链...";
  try {
    const p = h.saved_fid
      ? await call<PreparedLink>("prepare_my_download", {
          fid: h.saved_fid,
          name: h.name,
          size: h.size,
        })
      : await call<PreparedLink>("prepare_share_download", {
          pwdId: h.pwd_id,
          stoken: h.stoken,
          fid: h.fid,
          token: h.token,
          name: h.name,
          size: h.size,
          transfer: false,
        });
    await startDownload(p, h.dest_dir, {
      token: h.token,
      pwdId: h.pwd_id,
      stoken: h.stoken,
    });
  } catch (e) {
    console.error("[resume-history]", e);
    status.value = "续传失败: " + e;
  } finally {
    busy.value = false;
  }
}

async function clearHistory() {
  try {
    await call("clear_history");
    history.value = [];
  } catch (e) {
    console.error("[clear-history]", e);
  }
}

async function clearParseHistory() {
  try {
    await call("clear_parse_history");
    parseHistory.value = [];
  } catch (e) {
    console.error("[clear-parse-history]", e);
  }
}

function fmtTime(ts: number): string {
  if (!ts) return "";
  const d = new Date(ts * 1000);
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(
    d.getMinutes()
  )}`;
}

function stateText(s: string): string {
  switch (s) {
    case "done":
      return "已完成";
    case "paused":
      return "已暂停";
    case "error":
      return "失败";
    case "cancelled":
      return "已取消";
    default:
      return s;
  }
}

onMounted(async () => {
  await refreshSession();
  await refreshHistory();
  await refreshParseHistory();

  await onDownloadEvent((p) => {
    if (taskId.value && p.task_id !== taskId.value) return;
    switch (p.state) {
      case "started":
      case "progress":
        dlState.value = "downloading";
        if (p.total > 0) progress.value.total = p.total;
        progress.value.downloaded = p.downloaded;
        speed.value = p.speed || 0;
        lastSpeedAt = Date.now();
        break;
      case "done":
        dlState.value = "done";
        progress.value.downloaded = progress.value.total;
        speed.value = 0;
        status.value = "下载完成";
        refreshHistory();
        break;
      case "paused":
        dlState.value = "paused";
        speed.value = 0;
        status.value = "已暂停（可继续）";
        refreshHistory();
        break;
      case "cancelled":
        dlState.value = "cancelled";
        speed.value = 0;
        status.value = "已取消";
        progress.value = { downloaded: 0, total: 0 };
        taskId.value = null;
        refreshHistory();
        break;
      case "error":
        dlState.value = "error";
        speed.value = 0;
        dlError.value = p.error || "未知错误";
        status.value = "下载失败: " + dlError.value;
        refreshHistory();
        break;
    }
  });

  // 1.5 秒没有新进展就把速度归零：断流时别一直显示卡住的旧数字。
  window.setInterval(() => {
    if (dlState.value === "downloading" && lastSpeedAt && Date.now() - lastSpeedAt > 1500) {
      speed.value = 0;
    }
  }, 500);
});
</script>

<template>
  <main class="app">
    <h1>鸽子下载</h1>

    <!-- 账号 -->
    <section class="card">
      <div class="sub-head" style="margin-bottom: 8px">
        <label style="margin: 0">夸克账号</label>
        <span class="badge" :class="loggedIn ? 'badge-ok' : 'badge-off'">
          {{ loggedIn ? "已登录" : "未登录" }}
        </span>
      </div>

      <div class="status">{{ sessionMsg }}</div>

      <div v-if="!loggedIn" class="row">
        <template v-if="!isWeb">
          <button v-if="!loginPending" :disabled="busy" @click="doLogin">网页登录</button>
          <template v-else>
            <button :disabled="busy" @click="confirmLogin">我已登录</button>
            <button class="ghost" @click="cancelLogin">取消</button>
          </template>
        </template>
        <button :disabled="busy || loginPending" @click="doQrLogin">扫码登录</button>
        <button class="ghost tiny" @click="showManual = !showManual">
          {{ showManual ? "收起 Cookie 输入" : "填写 Cookie" }}
        </button>
      </div>

      <div v-if="!loggedIn" class="hint">
        「扫码登录」用夸克 App 扫一下即可，桌面端与 Web 端都支持；扫码不可用时，也可以从浏览器
        开发者工具复制 Cookie（必须含 <code>__pus</code> 与 <code>__puus</code>）粘贴到下面。
      </div>

      <div v-else class="row">
        <button class="ghost" :disabled="busy" @click="doLogout">退出登录</button>
      </div>

      <div v-if="showManual && !loggedIn" style="margin-top: 10px">
        <textarea
          v-model="manualCookie"
          rows="3"
          placeholder="__puus=...; __pus=...; （浏览器登录 pan.quark.cn 后从 DevTools 复制）"
        ></textarea>
        <div class="row">
          <button class="ghost" :disabled="busy" @click="saveManualCookie">保存 Cookie</button>
        </div>
      </div>
    </section>

    <!-- 视图切换 -->
    <div class="tabs">
      <button class="tab" :class="{ active: tab === 'share' }" @click="switchTab('share')">
        分享下载
      </button>
      <button class="tab" :class="{ active: tab === 'mine' }" @click="switchTab('mine')">
        我的网盘
      </button>
    </div>

    <!-- 分享 -->
    <section v-if="tab === 'share'" class="card">
      <label>分享链接 / 文案</label>
      <input v-model="shareInput" placeholder="https://pan.quark.cn/s/xxxx 提取码：abcd" />
      <div class="row">
        <input v-model="passcode" class="passcode" placeholder="提取码（可空）" />
        <button :disabled="busy" @click="parseShare">解析分享</button>
      </div>
      <div v-if="parseHistory.length" class="sub">
        <div class="sub-head">
          <span>最近解析</span>
          <button class="ghost tiny" @click="clearParseHistory">清空</button>
        </div>
        <ul class="mini-list">
          <li
            v-for="h in parseHistory.slice(0, 8)"
            :key="h.input + h.passcode"
            @click="useParseHistory(h)"
          >
            <span class="mini-name">{{ h.input }}</span>
            <span class="mini-time">{{ fmtTime(h.time) }}</span>
          </li>
        </ul>
      </div>

      <div v-if="shareStack.length > 1" class="row" style="margin-top: 12px">
        <button class="ghost" :disabled="busy" @click="shareUp">← 返回上级</button>
        <span class="crumb">{{ shareStack.map((d) => d.name).join(" / ") }}</span>
      </div>

      <ul v-if="files.length" class="file-list">
        <li v-for="f in files" :key="f.fid">
          <span class="fname" :class="{ link: f.is_dir }" @click="f.is_dir && openShareDir(f)">
            {{ f.is_dir ? "📁" : "📄" }} {{ f.name }}
          </span>
          <span class="fsize">{{ fmtSize(f.size) }}</span>
          <button :disabled="busy" @click="f.is_dir ? openShareDir(f) : downloadShareFile(f)">
            {{ f.is_dir ? "进入" : "下载" }}
          </button>
        </li>
      </ul>
    </section>

    <!-- 我的网盘 -->
    <section v-else class="card">
      <div class="sub-head" style="margin-bottom: 8px">
        <span class="crumb">{{ myStack.map((d) => d.name).join(" / ") }}</span>
        <button class="ghost tiny" :disabled="busy || !loggedIn" @click="cleanupTemp">
          清空临时转存
        </button>
      </div>

      <div v-if="!loggedIn" class="status">登录后可以浏览自己的网盘并直接下载。</div>

      <div v-if="myStack.length > 1" class="row" style="margin-bottom: 8px">
        <button class="ghost" :disabled="busy" @click="myUp">← 返回上级</button>
      </div>

      <ul v-if="myFiles.length" class="file-list">
        <li v-for="f in myFiles" :key="f.fid">
          <span class="fname" :class="{ link: f.is_dir }" @click="f.is_dir && openMyDir(f)">
            {{ f.is_dir ? "📁" : "📄" }} {{ f.name }}
          </span>
          <span class="fsize">{{ fmtSize(f.size) }}</span>
          <button
            v-if="!f.is_dir"
            class="ghost tiny"
            :disabled="busy"
            @click="deleteMyFile(f)"
          >
            删除
          </button>
          <button :disabled="busy" @click="f.is_dir ? openMyDir(f) : downloadMyFile(f)">
            {{ f.is_dir ? "进入" : "下载" }}
          </button>
        </li>
      </ul>
    </section>

    <section class="card">
      <div class="status">{{ status }}</div>

      <div v-if="currentName" class="progress-head">
        <span>{{ currentName }}</span>
        <span>{{ percent }}%</span>
      </div>
      <div v-if="currentName" class="bar">
        <div class="fill" :style="{ width: percent + '%' }"></div>
      </div>
      <div v-if="currentName" class="progress-foot">
        {{ fmtSize(progress.downloaded) }} / {{ fmtSize(progress.total) }}
        <span v-if="dlState === 'downloading' && speed > 0" class="speed">
          · {{ fmtSpeed(speed) }}</span
        >
        <span v-if="dlState === 'paused'" class="warn">· 已暂停</span>
        <span v-else-if="dlState === 'done'" class="ok">· 完成</span>
        <span v-else-if="dlState === 'cancelled'" class="warn">· 已取消</span>
        <span v-else-if="dlState === 'error'" class="err">· {{ dlError }}</span>
        <span v-else-if="dlState === 'downloading'">· 下载中</span>
      </div>
      <div
        class="row"
        v-if="currentName && (dlState === 'downloading' || dlState === 'paused' || dlState === 'error')"
      >
        <button v-if="dlState === 'downloading'" @click="pauseDownload">暂停</button>
        <button v-if="dlState === 'paused'" @click="resumeDownload">继续</button>
        <button v-if="dlState === 'error'" @click="restartWithFreshLink">
          重试（刷新直链续传）
        </button>
        <button class="ghost" @click="cancelDownload">
          {{ dlState === "error" ? "放弃" : "取消" }}
        </button>
      </div>
    </section>

    <section v-if="history.length" class="card">
      <div class="sub-head">
        <label style="margin: 0">下载历史</label>
        <button class="ghost tiny" @click="clearHistory">清空</button>
      </div>
      <ul class="mini-list">
        <li v-for="h in history" :key="h.dest_path">
          <span class="mini-name">
            <span :class="h.state === 'done' ? 'ok' : 'warn'">[{{ stateText(h.state) }}]</span>
            {{ h.name }}
          </span>
          <span class="mini-time">
            {{ fmtSize(h.size) }}
            <template v-if="h.avg_speed > 0"> · {{ fmtSpeed(h.avg_speed) }}</template>
            · {{ fmtTime(h.time) }}
          </span>
          <button
            v-if="h.state !== 'done'"
            class="tiny"
            :disabled="busy"
            @click="resumeFromHistory(h)"
          >
            续传
          </button>
        </li>
      </ul>
    </section>

    <!-- 扫码登录 -->
    <div v-if="qrOpen" class="overlay" @click.self="closeQr">
      <div class="modal">
        <div class="modal-head">
          <span>扫码登录夸克</span>
          <button class="ghost tiny" @click="closeQr">关闭</button>
        </div>
        <div class="qr-box">
          <img v-if="qrSvg" :src="qrSvg" alt="登录二维码" />
          <div v-else class="qr-placeholder">获取中...</div>
        </div>
        <div class="qr-msg">{{ qrMessage }}</div>
        <div class="row" style="justify-content: center">
          <button class="ghost" :disabled="qrStage !== 'expired'" @click="doQrLogin">
            刷新二维码
          </button>
        </div>
      </div>
    </div>

    <!-- 选择下载目录（Web 端） -->
    <div v-if="dirOpen" class="overlay" @click.self="cancelDirPick">
      <div class="modal">
        <div class="modal-head">
          <span>选择下载目录</span>
          <button class="ghost tiny" @click="cancelDirPick">关闭</button>
        </div>
        <div class="crumb" style="margin-bottom: 8px">{{ dirPath || "..." }}</div>
        <div class="row" style="margin: 0 0 8px">
          <button class="ghost tiny" :disabled="!dirParent" @click="browseTo(dirParent || '')">
            ← 上一级
          </button>
          <button class="ghost tiny" @click="browseTo('')">主目录</button>
        </div>
        <ul v-if="dirItems.length" class="mini-list dir-list">
          <li v-for="d in dirItems" :key="d.path" @click="browseTo(d.path)">
            <span class="mini-name">📁 {{ d.name }}</span>
          </li>
        </ul>
        <div v-else class="status">这里没有子目录</div>
        <div class="row">
          <button :disabled="!dirPath" @click="confirmDirPick">选用此目录</button>
          <button class="ghost" @click="cancelDirPick">取消</button>
        </div>
      </div>
    </div>
  </main>
</template>

<style>
:root {
  font-family: -apple-system, BlinkMacSystemFont, "PingFang SC", "Microsoft YaHei",
    Inter, Avenir, Helvetica, Arial, sans-serif;
  font-size: 15px;
  color: #1f2328;
  background: #f5f6f8;
}
* {
  box-sizing: border-box;
}
.app {
  max-width: 900px;
  margin: 0 auto;
  padding: 24px 20px 60px;
}
h1 {
  font-size: 20px;
  font-weight: 600;
  margin: 0 0 20px;
}
.card {
  background: #fff;
  border: 1px solid #e3e6ea;
  border-radius: 12px;
  padding: 16px;
  margin-bottom: 16px;
}
label {
  display: block;
  font-size: 13px;
  color: #57606a;
  margin-bottom: 8px;
}
textarea,
input {
  width: 100%;
  border: 1px solid #d0d7de;
  border-radius: 8px;
  padding: 9px 11px;
  font-size: 14px;
  font-family: inherit;
  outline: none;
  background: #fff;
}
textarea:focus,
input:focus {
  border-color: #2f81f7;
}
.row {
  display: flex;
  gap: 8px;
  margin-top: 10px;
  align-items: center;
}
.passcode {
  max-width: 220px;
}
button {
  border: none;
  border-radius: 8px;
  padding: 9px 16px;
  font-size: 14px;
  font-weight: 500;
  background: #2f81f7;
  color: #fff;
  cursor: pointer;
  transition: background 0.15s;
}
button:hover:not(:disabled) {
  background: #1f6feb;
}
button:disabled {
  background: #b0b8c1;
  cursor: not-allowed;
}
.tabs {
  display: flex;
  gap: 6px;
  margin-bottom: 12px;
}
.tab {
  background: #eef0f2;
  color: #57606a;
  padding: 7px 18px;
  font-size: 14px;
}
.tab.active {
  background: #2f81f7;
  color: #fff;
}
.badge {
  font-size: 12px;
  padding: 2px 10px;
  border-radius: 999px;
}
.badge-ok {
  background: #dafbe1;
  color: #1a7f37;
}
.badge-off {
  background: #eef0f2;
  color: #8b949e;
}
.status {
  font-size: 13px;
  color: #57606a;
  margin-bottom: 10px;
  min-height: 18px;
}
.file-list {
  list-style: none;
  margin: 0;
  padding: 0;
}
.file-list li {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 8px 0;
  border-top: 1px solid #f0f2f4;
}
.fname {
  flex: 1;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.fsize {
  color: #8b949e;
  font-size: 13px;
  min-width: 80px;
  text-align: right;
}
.progress-head {
  display: flex;
  justify-content: space-between;
  font-size: 13px;
  margin-bottom: 8px;
}
.bar {
  height: 10px;
  background: #eef0f2;
  border-radius: 6px;
  overflow: hidden;
}
.fill {
  height: 100%;
  background: linear-gradient(90deg, #2f81f7, #58a6ff);
  transition: width 0.2s;
}
.progress-foot {
  font-size: 12px;
  color: #8b949e;
  margin-top: 8px;
}
.err {
  color: #cf222e;
}
.speed {
  color: #2f81f7;
  font-weight: 500;
}
.hint {
  font-size: 12px;
  color: #57606a;
  line-height: 1.7;
  margin-top: 10px;
  background: #f6f8fa;
  border-radius: 8px;
  padding: 8px 10px;
}
.hint code {
  background: #eef0f2;
  padding: 0 4px;
  border-radius: 4px;
}
.overlay {
  position: fixed;
  inset: 0;
  background: rgba(31, 35, 40, 0.45);
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 20px;
  z-index: 20;
}
.modal {
  background: #fff;
  border-radius: 12px;
  padding: 16px;
  width: 100%;
  max-width: 420px;
  max-height: 86vh;
  overflow: auto;
  box-shadow: 0 12px 40px rgba(31, 35, 40, 0.25);
}
.modal-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 14px;
  font-weight: 600;
  margin-bottom: 12px;
}
.qr-box {
  display: flex;
  align-items: center;
  justify-content: center;
  min-height: 220px;
}
.qr-box img {
  width: 220px;
  height: 220px;
}
.qr-placeholder {
  color: #8b949e;
  font-size: 13px;
}
.qr-msg {
  text-align: center;
  font-size: 13px;
  color: #57606a;
  margin: 10px 0;
}
.dir-list {
  max-height: 320px;
  overflow: auto;
  border: 1px solid #f0f2f4;
  border-radius: 8px;
  padding: 4px 8px;
}
.dir-list li {
  cursor: pointer;
}
.ok {
  color: #1a7f37;
}
.warn {
  color: #9a6700;
}
.ghost {
  background: #eef0f2;
  color: #1f2328;
}
.ghost:hover:not(:disabled) {
  background: #e1e4e8;
}
.link {
  cursor: pointer;
  color: #2f81f7;
}
.crumb {
  font-size: 12px;
  color: #8b949e;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.sub {
  margin-top: 14px;
  border-top: 1px solid #f0f2f4;
  padding-top: 10px;
}
.sub-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 13px;
  color: #57606a;
  margin-bottom: 6px;
}
.mini-list {
  list-style: none;
  margin: 0;
  padding: 0;
}
.mini-list li {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 5px 0;
  font-size: 13px;
  cursor: default;
}
.mini-list li:hover {
  background: #f6f8fa;
}
.mini-name {
  flex: 1;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.mini-time {
  color: #8b949e;
  font-size: 12px;
  white-space: nowrap;
}
.tiny {
  padding: 3px 10px;
  font-size: 12px;
  border-radius: 6px;
}
</style>
