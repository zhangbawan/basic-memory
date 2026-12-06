import {fetchStatus, tool} from "./mcp.js";

const $ = id => document.getElementById(id);
const get = id => $(id).value;
const date = new Intl.DateTimeFormat("zh-CN", {dateStyle: "medium"});
const dateTime = new Intl.DateTimeFormat("zh-CN", {dateStyle: "short", timeStyle: "medium"});
const mobile = matchMedia("(max-width: 720px)");
const state = {view: "notes", project: "", folder: "/", query: "", note: null, draft: null, entries: [], page: 0};
const markdown = window.markdownit({html: false, linkify: false}).disable("image");

let listVersion = 0;
let noteVersion = 0;
let saving = false;

markdown.renderer.rules.link_open = (tokens, index, options, env, renderer) => {
  const token = tokens[index];
  const href = token.attrGet("href") || "";
  token.attrSet("target", "_blank");
  token.attrSet("rel", "noopener noreferrer");
  if (!/^(https?:\/\/|mailto:|#)/i.test(href)) token.attrSet("href", "#");
  return renderer.renderToken(tokens, index, options);
};

function status(id, message = "", error = false) {
  $(id).textContent = message;
  $(id).classList.toggle("error", error);
}

function showProblem(id, error) {
  const copy = error.name === "TimeoutError" ? "请求超时，请重试。" : error.message;
  status(id, copy, true);
}

function button(text, click) {
  const item = document.createElement("button");
  item.type = "button";
  item.textContent = text;
  item.addEventListener("click", click);
  return item;
}

function relativePath(path) {
  return String(path ?? "").replace(/^\/+|\/+$/g, "");
}

function subpath(folder, name) {
  return [relativePath(folder), name].filter(Boolean).join("/");
}

function readDate(value) {
  const stamp = new Date(value);
  return value && !Number.isNaN(stamp.getTime()) ? date.format(stamp) : "";
}

function readDateTime(value) {
  const stamp = new Date(value);
  return value && !Number.isNaN(stamp.getTime()) ? dateTime.format(stamp) : "-";
}

function formatUptime(secs) {
  const s = Number(secs || 0);
  const d = Math.floor(s / 86400);
  const h = Math.floor((s % 86400) / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (d > 0) return `${d}天 ${h}小时`;
  if (h > 0) return `${h}小时 ${m}分`;
  return `${m}分 ${s % 60}秒`;
}

function switchView(view) {
  state.view = view;
  const isNotes = view === "notes";
  $("view-notes").hidden = !isNotes;
  $("view-monitor").hidden = isNotes;
  $("search-form").hidden = !isNotes;
  $("new-note").hidden = !isNotes;
  $("tab-notes").classList.toggle("active", isNotes);
  $("tab-notes").setAttribute("aria-pressed", String(isNotes));
  $("tab-monitor").classList.toggle("active", !isNotes);
  $("tab-monitor").setAttribute("aria-pressed", String(!isNotes));
  if (!isNotes) void loadMonitor();
}

function cell(text, className = "") {
  const td = document.createElement("td");
  if (className) td.className = className;
  td.textContent = text;
  return td;
}

function badgeCell(text, kind) {
  const td = document.createElement("td");
  const span = document.createElement("span");
  span.className = `badge badge-${kind}`;
  span.textContent = text;
  td.append(span);
  return td;
}

function kpiCard(label, value, sub) {
  const card = document.createElement("div");
  card.className = "kpi-card";
  const l = document.createElement("p");
  l.className = "kpi-label";
  l.textContent = label;
  const v = document.createElement("p");
  v.className = "kpi-value";
  v.textContent = value;
  const s = document.createElement("p");
  s.className = "kpi-sub";
  s.textContent = sub;
  card.append(l, v, s);
  return card;
}

async function loadMonitor() {
  $("monitor-refresh").disabled = true;
  const includeWebUi = Boolean($("monitor-show-webui")?.checked);
  status("monitor-status", "正在加载服务状态…");
  try {
    const data = await fetchStatus(includeWebUi);
    const srv = data.server || {};
    const db = data.database || {};
    const idx = data.index || {};
    const sum = data.summary || {};
    const webUiCount = sum.web_ui_calls ?? 0;
    const toggleLabel = $("monitor-show-webui-label");
    if (toggleLabel) {
      toggleLabel.textContent = includeWebUi
        ? `显示 web-ui 浏览记录（含 ${webUiCount} 条）`
        : `显示 web-ui 浏览记录（已隐藏 ${webUiCount} 条）`;
    }

    $("monitor-kpis").replaceChildren(
      kpiCard(
        "进程内存 (RSS)",
        srv.rss_mib != null ? `${srv.rss_mib} MiB` : "N/A",
        `版本 v${srv.version || "-"} · 运行 ${formatUptime(srv.uptime_secs)}`
      ),
      kpiCard(
        "PostgreSQL",
        db.connected ? "在线" : "异常",
        `连接池 ${db.pool_size ?? 0}（空闲 ${db.pool_idle ?? 0}）`
      ),
      kpiCard(
        "知识库索引",
        `${idx.notes ?? 0} 篇笔记`,
        `${idx.projects ?? 0} 项目 · ${idx.observations ?? 0} 观测 · ${idx.relations ?? 0} 双链`
      ),
      kpiCard(
        "Agent 读写统计",
        `${sum.agent_read_calls ?? 0} 读 / ${sum.agent_write_calls ?? 0} 写`,
        `报错 ${sum.agent_error_calls ?? 0} · web-ui 浏览 ${webUiCount}`
      ),
      kpiCard(
        "最近同步",
        `${idx.last_sync_ms ?? 0} ms`,
        `${readDateTime(idx.last_sync_at)} · 模式 ${srv.identity_mode || "prefer"}`
      )
    );

    const clientsBody = $("monitor-clients");
    clientsBody.replaceChildren();
    const clients = Array.isArray(data.clients) ? data.clients : [];
    if (!clients.length) {
      const tr = document.createElement("tr");
      const td = cell(includeWebUi ? "暂无客户端调用记录" : "暂无真实 Agent 调用记录");
      td.colSpan = 11;
      tr.append(td);
      clientsBody.append(tr);
    } else {
      for (const c of clients) {
        const tr = document.createElement("tr");
        const srcKind = c.identity_source === "header" ? "ok" : "warn";
        const writeCount = c.write_calls ?? 0;
        tr.append(
          cell(c.machine || "-", "mono"),
          cell(c.agent || "-", "mono"),
          cell(c.auth_user || "-"),
          badgeCell(c.identity_source || "fallback", srcKind),
          cell(String(c.sessions ?? 0)),
          cell(String(c.read_calls ?? 0)),
          writeCount > 0 ? badgeCell(String(writeCount), "ok") : cell("0"),
          cell(String(c.total_calls ?? 0)),
          cell(String(c.error_calls ?? 0)),
          cell(`${c.avg_duration_ms ?? 0} ms`),
          cell(readDateTime(c.last_seen_at))
        );
        clientsBody.append(tr);
      }
    }

    const toolsBody = $("monitor-tools");
    toolsBody.replaceChildren();
    const tools = Array.isArray(data.tools) ? data.tools : [];
    if (!tools.length) {
      const tr = document.createElement("tr");
      const td = cell("暂无工具调用记录");
      td.colSpan = 5;
      tr.append(td);
      toolsBody.append(tr);
    } else {
      for (const t of tools) {
        const tr = document.createElement("tr");
        tr.append(
          cell(t.tool_name, "mono"),
          badgeCell(t.is_write ? "写" : "读", t.is_write ? "ok" : "muted"),
          cell(String(t.total_calls ?? 0)),
          cell(String(t.error_calls ?? 0)),
          cell(`${t.avg_duration_ms ?? 0} ms`)
        );
        toolsBody.append(tr);
      }
    }

    const recentBody = $("monitor-recent");
    recentBody.replaceChildren();
    const recent = Array.isArray(data.recent_calls) ? data.recent_calls : [];
    if (!recent.length) {
      const tr = document.createElement("tr");
      const td = cell(includeWebUi ? "暂无流水记录" : "暂无真实 Agent 调用流水");
      td.colSpan = 7;
      tr.append(td);
      recentBody.append(tr);
    } else {
      for (const r of recent) {
        const tr = document.createElement("tr");
        const targetLabel = [r.project, r.target].filter(Boolean).join(" / ") || "-";
        const ok = r.status === "ok";
        tr.append(
          cell(readDateTime(r.occurred_at)),
          cell(`${r.machine} · ${r.agent}`, "mono"),
          badgeCell(r.is_write ? "写" : "读", r.is_write ? "ok" : "muted"),
          cell(r.tool_name, "mono"),
          cell(targetLabel, "wrap-cell"),
          badgeCell(ok ? "ok" : (r.error_code || "error"), ok ? "ok" : "err"),
          cell(`${r.duration_ms ?? 0} ms`)
        );
        recentBody.append(tr);
      }
    }

    status("monitor-status", `已更新 · ${readDateTime(new Date().toISOString())}（保留最近 ${srv.audit_retention_days ?? 30} 天流水）`);
  } catch (error) {
    showProblem("monitor-status", error);
  } finally {
    $("monitor-refresh").disabled = false;
  }
}

function drawBreadcrumb() {
  const nodes = $("breadcrumb");
  nodes.replaceChildren();
  const parts = relativePath(state.folder).split("/").filter(Boolean);
  const root = button("全部笔记", () => openFolder("/"));
  nodes.append(root);
  if (parts.length === 0 && !state.query) root.setAttribute("aria-current", "page");

  for (const [index, part] of parts.entries()) {
    const divider = document.createElement("span");
    divider.textContent = "/";
    divider.setAttribute("aria-hidden", "true");
    const folder = button(part, () => openFolder(parts.slice(0, index + 1).join("/")));
    if (index === parts.length - 1 && !state.query) folder.setAttribute("aria-current", "page");
    nodes.append(divider, folder);
  }
}

function drawEntries() {
  const nodes = $("notes");
  nodes.replaceChildren();
  for (const entry of state.entries) {
    const folder = entry.type === "folder" || entry.type === "directory";
    const path = entry.file_path ?? entry.path ?? (folder ? subpath(state.folder, entry.name) : entry.permalink);
    if (!path) continue;
    const item = document.createElement("li");
    const row = button("", () => folder ? openFolder(relativePath(path)) : openNote(path));
    const heading = document.createElement("strong");
    heading.textContent = entry.title || entry.name || path;
    const metadata = document.createElement("small");
    metadata.textContent = folder ? "文件夹" : [state.query ? path : "笔记", readDate(entry.updated_at ?? entry.last_modified)].filter(Boolean).join(" · ");
    row.append(heading, metadata);
    if (!folder && state.note?.identifier === path) row.setAttribute("aria-current", "true");
    item.append(row);
    nodes.append(item);
  }
}

async function loadList(append = false) {
  if (!state.project) return;
  const version = ++listVersion;
  const page = append ? state.page + 1 : 1;
  const {project, folder, query} = state;
  $("more").disabled = true;
  if (!append) {
    state.entries = [];
    $("more").hidden = true;
    $("list-title").textContent = query ? "搜索结果" : "笔记";
    drawBreadcrumb();
    drawEntries();
  }
  status("list-status", append ? "正在加载更多…" : "正在加载…");
  try {
    const common = {project, page, page_size: 30};
    const result = query
      ? await tool("bm_search", {...common, query, mode: "text", compact: true, items: ["note"]})
      : await tool("bm_list", {...common, path: folder});
    if (version !== listVersion) return;
    const items = query ? result?.results : result?.nodes;
    if (!Array.isArray(items)) throw new Error("Basic Memory 返回了无法识别的列表。");
    state.entries = append ? state.entries.concat(items) : items;
    state.page = page;
    drawEntries();
    $("more").hidden = !result.has_more;
    $("more").disabled = false;
    const empty = query ? "没有找到匹配的笔记。" : "这个文件夹还没有笔记。";
    status("list-status", state.entries.length ? (result.total ?? state.entries.length) + " 项" : empty);
  } catch (error) {
    if (version !== listVersion) return;
    $("more").disabled = false;
    showProblem("list-status", error);
  }
}

function hasChanges() {
  return state.draft && (get("markdown") !== state.draft.content || get("filename") !== state.draft.filename);
}

function leaveDraft() {
  if (saving) return false;
  if (hasChanges() && !window.confirm("放弃这篇笔记中未保存的修改？")) return false;
  state.draft = null;
  showReader();
  return true;
}

function openFolder(folder) {
  if (!leaveDraft()) return;
  state.folder = folder || "/";
  state.query = "";
  $("search").value = "";
  void loadList();
}

function noteBody(content) {
  return content.replace(/^(?:\uFEFF)?---\r?\n[\s\S]*?\r?\n---(?:\r?\n|$)/, "");
}

function showReader(message = "") {
  $("editor").hidden = true;
  $("note").hidden = !state.note;
  $("reader-empty").hidden = Boolean(state.note);
  status("reader-status", message);
  if (!state.note) return;
  $("note-title").textContent = state.note.title || state.note.identifier.split("/").at(-1);
  $("note-path").textContent = state.note.file_path || state.note.identifier;
  $("edit").hidden = !state.note.checksum || Boolean(state.note.partial);
  $("note-content").innerHTML = markdown.render(noteBody(state.note.content));
}

async function openNote(identifier, navigate = true, message = "") {
  if (!leaveDraft()) return;
  const version = ++noteVersion;
  const project = state.project;
  status("reader-status", "正在读取笔记…");
  try {
    const note = await tool("bm_read", {project, identifier});
    if (version !== noteVersion) return;
    if (typeof note?.content !== "string") throw new Error("此文件无法作为 Markdown 笔记显示。");
    state.note = {...note, identifier};
    showReader(message || (note.partial ? "此处显示的是部分内容。" : ""));
    drawEntries();
    if (navigate && mobile.matches) $("note").scrollIntoView({block: "start"});
  } catch (error) {
    if (version === noteVersion) showProblem("reader-status", error);
  }
}

function startEditing(create) {
  if (!leaveDraft() || !state.project || (!create && !state.note?.checksum)) return;
  noteVersion++;
  state.draft = {
    create,
    file: create ? null : state.note,
    content: create ? "" : state.note.content,
    filename: "",
  };
  $("editor-title").textContent = create ? "新建笔记" : "编辑笔记";
  $("filename").required = create;
  $("filename").value = "";
  $("editor-path").hidden = !create;
  $("markdown").value = state.draft.content;
  $("editor").hidden = false;
  $("reader-empty").hidden = true;
  $("note").hidden = true;
  status("editor-status", create ? "保存到 " + state.project + (state.folder === "/" ? "/" : "/" + state.folder + "/") : "");
  status("reader-status");
  (create ? $("filename") : $("markdown")).focus();
}

async function saveNote(event) {
  event.preventDefault();
  if (saving || !state.draft) return;
  const {create, file} = state.draft;
  let name = get("filename").trim();
  if (create && (!name || name.startsWith(".") || /[\\/:*?"<>|\u0000-\u001f]/.test(name))) {
    status("editor-status", "请输入有效的文件名。", true);
    return;
  }
  if (create && !/\.md$/i.test(name)) name += ".md";
  const identifier = create ? subpath(state.folder, name) : file.file_path || file.identifier;
  const content = get("markdown");
  const project = state.project;
  const guard = create ? {overwrite: false} : {expected_checksum: file.checksum};
  saving = true;
  $("save").disabled = $("cancel").disabled = $("project").disabled = true;
  $("markdown").readOnly = $("filename").readOnly = true;
  status("editor-status", "正在保存…");
  let destination;
  try {
    const result = await tool("bm_write", {project, identifier, content, ...guard});
    destination = result?.file_path || identifier;
    state.draft = null;
  } catch (error) {
    if (error.code === "REVISION_CONFLICT") {
      status("editor-status", "这篇笔记已被其他客户端更新。当前草稿仍在，请先复制草稿，再重新打开笔记核对改动。", true);
    } else if (error.code === "OUTCOME_UNKNOWN" || error.name === "TimeoutError" || error instanceof TypeError) {
      status("editor-status", "保存结果未知。当前草稿仍在，请先核对服务器上的笔记。", true);
    } else {
      showProblem("editor-status", error);
    }
  } finally {
    saving = false;
    $("save").disabled = $("cancel").disabled = $("project").disabled = false;
    $("markdown").readOnly = $("filename").readOnly = false;
  }
  if (destination) {
    state.note = null;
    showReader();
    await openNote(destination, false, "已保存");
    void loadList();
  }
}

async function initialize() {
  $("refresh").disabled = true;
  try {
    const data = await tool("bm_project_list", {});
    const projects = data?.projects;
    if (!Array.isArray(projects) || !projects.length) throw new Error("没有找到可用的 Basic Memory 项目。");
    const options = projects.map(project => {
      const label = project.display_name || project.qualified_name || project.name;
      return new Option(label, project.qualified_name || project.name);
    });
    $("project").replaceChildren(...options);
    const fallback = projects.find(project => project.is_default) || projects[0];
    state.project = fallback.qualified_name || fallback.name;
    $("project").value = state.project;
    $("project").disabled = $("new-note").disabled = false;
    await loadList();
  } catch (error) {
    showProblem("list-status", error);
  } finally {
    $("refresh").disabled = false;
  }
}

$("tab-notes").addEventListener("click", () => switchView("notes"));
$("tab-monitor").addEventListener("click", () => switchView("monitor"));
$("monitor-refresh").addEventListener("click", () => void loadMonitor());
$("monitor-show-webui").addEventListener("change", () => void loadMonitor());

$("project").addEventListener("change", () => {
  if (!leaveDraft()) {
    $("project").value = state.project;
    return;
  }
  state.project = get("project");
  state.note = null;
  noteVersion++;
  showReader();
  openFolder("/");
});
$("search-form").addEventListener("submit", event => {
  event.preventDefault();
  state.query = get("search").trim();
  void loadList();
});
$("refresh").addEventListener("click", () => state.project ? loadList() : initialize());
$("more").addEventListener("click", () => loadList(true));
$("new-note").addEventListener("click", () => startEditing(true));
$("edit").addEventListener("click", () => startEditing(false));
$("cancel").addEventListener("click", () => leaveDraft());
$("editor").addEventListener("submit", saveNote);
window.addEventListener("beforeunload", event => {
  if (hasChanges() || saving) event.preventDefault();
});

void initialize();
