// @ts-check
// HTTP 接口封装：错误统一抛 Error（信息取响应正文）。

/** @param {Response} response */
async function checked(response) {
  if (response.ok) return response;
  throw new Error((await response.text()) || `HTTP ${response.status}`);
}

/** @param {string} url */
export async function getJson(url) {
  return (await checked(await fetch(url))).json();
}

/** @param {string} url @param {any} body @param {string} [method] */
export async function sendJson(url, body, method = "POST") {
  const response = await fetch(url, {
    method,
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  const text = await (await checked(response)).text();
  return text ? JSON.parse(text) : {};
}

/** @param {string} url */
export async function deleteJson(url) {
  await checked(await fetch(url, { method: "DELETE" }));
}

/** @param {Record<string,any>} params */
export function query(params) {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value !== undefined && value !== null) search.set(key, String(value));
  }
  return search.toString();
}
