const endpoint = new URL("./mcp", window.location.href);
const statusEndpoint = new URL("./status", window.location.href);
let nextId = 0;
let connection;

class ResponseError extends Error {
  constructor(message, status) {
    super(message);
    this.status = status;
  }
}

async function readEventStream(response, id) {
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
  let buffer = "";
  let data = [];
  try {
    while (true) {
      const {done, value} = await reader.read();
      buffer += done ? "\n\n" : value;
      let lineEnd;
      while ((lineEnd = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, lineEnd).replace(/\r$/, "");
        buffer = buffer.slice(lineEnd + 1);
        if (line.startsWith("data:")) {
          data.push(line.slice(5).replace(/^ /, ""));
        } else if (line === "" && data.length) {
          const message = JSON.parse(data.join("\n"));
          data = [];
          if (message.id === id) return message;
        }
      }
      if (done) throw new Error("MCP 响应在返回结果前结束。");
    }
  } finally {
    void reader.cancel().catch(() => {});
  }
}

async function send(method, params, session, notify = false) {
  const id = ++nextId;
  const body = {jsonrpc: "2.0", method};
  if (params) body.params = params;
  if (!notify) body.id = id;
  const headers = {
    "Content-Type": "application/json",
    "Accept": "application/json, text/event-stream",
    "X-BM-Agent": "web-ui",
  };
  if (session?.id) headers["Mcp-Session-Id"] = session.id;
  if (session?.version) headers["MCP-Protocol-Version"] = session.version;

  const response = await fetch(endpoint, {
    method: "POST",
    headers,
    body: JSON.stringify(body),
    credentials: "same-origin",
    cache: "no-store",
    redirect: "error",
    signal: AbortSignal.timeout(30000),
  });
  if (!response.ok) {
    const message = response.status === 401
      ? "登录已失效。请重新打开页面并完成登录。"
      : "Basic Memory 请求失败（HTTP " + response.status + "）。";
    throw new ResponseError(message, response.status);
  }
  if (notify) return;
  const eventStream = response.headers.get("Content-Type")?.includes("text/event-stream");
  const message = eventStream ? await readEventStream(response, id) : await response.json();
  if (message.id !== id) throw new Error("MCP 响应与当前请求不匹配。");
  if (message.error) throw new Error(message.error.message || "MCP 请求失败。");
  return {result: message.result, sessionId: response.headers.get("Mcp-Session-Id")};
}

async function connect() {
  const {result, sessionId} = await send("initialize", {
    protocolVersion: "2025-11-25",
    capabilities: {},
    clientInfo: {name: "basic-memory-web", version: "1.1.0"},
  });
  if (!["2025-11-25", "2025-06-18", "2025-03-26"].includes(result?.protocolVersion)) {
    throw new Error("服务器返回了此页面不支持的 MCP 版本。");
  }
  const session = {id: sessionId, version: result.protocolVersion};
  await send("notifications/initialized", undefined, session, true);
  return session;
}

function resultData(result) {
  const structured = result?.structuredContent;
  let data = structured?.result ?? structured;
  if (data == null) {
    const item = result?.content?.find(block => block.type === "text");
    if (item) {
      try { data = JSON.parse(item.text); }
      catch { data = item.text; }
    }
  }
  if (result?.isError) {
    const error = new Error(data?.message ?? (typeof data === "string" ? data : "操作失败。"));
    error.code = data?.error;
    throw error;
  }
  return data;
}

export async function tool(name, args) {
  const active = connection ??= connect().catch(error => {
    connection = undefined;
    throw error;
  });
  const session = await active;
  try {
    const response = await send("tools/call", {
      name,
      arguments: {...args, output_format: "json"},
    }, session);
    return resultData(response.result);
  } catch (error) {
    if (error.status === 404 && session.id) {
      if (connection === active) connection = undefined;
      throw new Error("MCP 会话已结束。请刷新列表后重试。");
    }
    throw error;
  }
}

export async function fetchStatus(includeWebUi = false) {
  const url = new URL(statusEndpoint.href);
  url.searchParams.set("include_web_ui", includeWebUi ? "true" : "false");
  const response = await fetch(url, {
    method: "GET",
    credentials: "same-origin",
    cache: "no-store",
    redirect: "error",
    signal: AbortSignal.timeout(15000),
  });
  if (!response.ok) {
    const message = response.status === 401
      ? "登录已失效，请刷新页面重新登录。"
      : "获取监控状态失败（HTTP " + response.status + "）。";
    throw new ResponseError(message, response.status);
  }
  return response.json();
}
