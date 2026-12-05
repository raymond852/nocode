// @ts-check
// 桌面端把同源 `/api` 请求交给 Tauri IPC（进程内 axum Router，不经过端口）；
// 浏览器调试模式没有 `__TAURI__`，继续用原生 fetch。
import { fromBase64, toBase64 } from "./base64.js";

/** @returns {any} */
function tauri() {
  return /** @type {any} */ (window).__TAURI__ ?? null;
}

/**
 * 安装 fetch 桥。页面其余代码（以及将来新增的 fetch）都不用改：
 * 只接管本页面的 `/api/*`，静态资源、vendor 和外部地址照旧走原生 fetch。
 */
export function installFetchBridge() {
  const shell = tauri();
  if (!shell?.core?.invoke) return;
  const nativeFetch = window.fetch.bind(window);

  window.fetch = async (input, init = {}) => {
    const request = input instanceof Request ? input : null;
    const raw = request ? request.url : String(input);
    const url = new URL(raw, location.href);
    // 自定义协议（tauri://）的 origin 在部分 WebView 里是 "null"，按 protocol+host 比
    const sameOrigin =
      url.protocol === location.protocol && url.host === location.host;
    if (!sameOrigin || !url.pathname.startsWith("/api/")) {
      return nativeFetch(input, init);
    }
    const response = await shell.core.invoke("desktop_http", {
      request: {
        method: (init.method ?? request?.method ?? "GET").toUpperCase(),
        path: `${url.pathname}${url.search}`,
        headers: headerPairs(init.headers ?? request?.headers),
        body: await bodyBase64(init.body ?? request),
      },
    });
    const bytes = response.base64
      ? fromBase64(response.body)
      : new TextEncoder().encode(response.body);
    // 204/304 不允许带 body
    const empty = response.status === 204 || response.status === 304 || bytes.length === 0;
    return new Response(empty ? null : bytes, {
      status: response.status,
      headers: response.headers,
    });
  };
}

/**
 * @param {any} body
 * @returns {Promise<string>} base64；空体为空串
 */
async function bodyBase64(body) {
  if (body == null) return "";
  if (typeof body === "string") return toBase64(new TextEncoder().encode(body));
  if (body instanceof URLSearchParams) {
    return toBase64(new TextEncoder().encode(body.toString()));
  }
  if (body instanceof Request) {
    return toBase64(new Uint8Array(await body.arrayBuffer()));
  }
  if (body instanceof Blob) {
    return toBase64(new Uint8Array(await body.arrayBuffer()));
  }
  if (body instanceof ArrayBuffer) return toBase64(new Uint8Array(body));
  if (ArrayBuffer.isView(body)) {
    return toBase64(new Uint8Array(body.buffer, body.byteOffset, body.byteLength));
  }
  return toBase64(new TextEncoder().encode(String(body)));
}

/**
 * @param {any} headers
 * @returns {Array<[string, string]>}
 */
function headerPairs(headers) {
  if (!headers) return [];
  if (headers instanceof Headers) return [...headers.entries()];
  if (Array.isArray(headers)) {
    return headers.map(([name, value]) => [String(name), String(value)]);
  }
  return Object.entries(headers).map(([name, value]) => [name, String(value)]);
}
