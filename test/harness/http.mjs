import { HOST_URL } from "./paths.mjs";

export async function fetchRaw(url, { method = "GET", token, body, headers = {}, timeoutMs = 30_000 } = {}) {
  const reqHeaders = { ...headers };
  if (token) reqHeaders.Authorization = `Bearer ${token}`;
  if (body != null && !reqHeaders["content-type"]) {
    reqHeaders["content-type"] = "application/json";
  }

  const res = await fetch(url, {
    method,
    headers: reqHeaders,
    body: body != null ? (typeof body === "string" ? body : JSON.stringify(body)) : undefined,
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await res.text();
  let json;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    json = text;
  }
  return { status: res.status, ok: res.ok, headers: res.headers, text, json };
}

export function warmHeader(res) {
  return res.headers.get("x-lacho-warm");
}

export function wakeMicros(res) {
  const v = res.headers.get("x-lacho-wake-micros");
  return v ? Number(v) : 0;
}

export async function forceCold(appId) {
  const res = await fetch(`${HOST_URL}/v1/control/reload/${appId}`, { method: "POST" });
  if (!res.ok) {
    throw new Error(`reload ${appId} → ${res.status}`);
  }
}

export async function pushHostPolicy(appId, limits) {
  const res = await fetch(`${HOST_URL}/v1/control/apps/${appId}/policy`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(limits),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(`push policy ${appId} → ${res.status}: ${text}`);
  }
}
