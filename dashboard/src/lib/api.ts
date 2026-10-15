export type Org = { id: string; name: string; role: string };
export type Me = {
  user?: { id?: string; name?: string; email?: string };
  orgs?: Org[];
};
export type Session = {
  authenticated: boolean;
  setup_needed: boolean;
  org_id?: string | null;
  me?: Me;
};

export class ApiError extends Error {
  status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers);
  if (init.body && !headers.has("content-type")) headers.set("content-type", "application/json");
  const res = await fetch(path, { ...init, headers, credentials: "same-origin" });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    const message = data?.error?.message || res.statusText || "Request failed";
    throw new ApiError(res.status, message);
  }
  return data as T;
}

export const session = () => request<Session>("/api/session");

export const v1 = {
  get: <T>(path: string) => request<T>(`/api${path}`),
  send: <T>(method: string, path: string, body?: unknown) =>
    request<T>(`/api${path}`, { method, body: body === undefined ? undefined : JSON.stringify(body) }),
};
