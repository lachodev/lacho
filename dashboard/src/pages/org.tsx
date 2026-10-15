import { FormEvent, useEffect, useState } from "react";
import { useOutletContext } from "react-router-dom";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { v1, type Session } from "../lib/api";
import { message } from "../lib/utils";

type Ctx = { session: Session; orgId: string };

export function Organization() {
  const { session, orgId } = useOutletContext<Ctx>();
  const org = session.me?.orgs?.find((o) => o.id === orgId);
  const [name, setName] = useState(org?.name ?? "");
  const [error, setError] = useState("");

  useEffect(() => { if (org?.name) setName(org.name); }, [org?.name]);

  async function save(e: FormEvent) {
    e.preventDefault();
    setError("");
    try {
      await v1.send("PATCH", `/v1/orgs/${orgId}`, { name });
    } catch (err) {
      setError(message(err));
    }
  }

  return (
    <div className="mx-auto max-w-lg p-8 space-y-4">
      <h1 className="text-xl font-semibold">Organization</h1>
      <p className="text-sm text-muted-foreground">Named from the first account. This server has one user.</p>
      {error && <p className="text-sm text-destructive">{error}</p>}
      <form className="flex gap-2" onSubmit={save}>
        <Input value={name} onChange={(e) => setName(e.target.value)} required />
        <Button type="submit">Save</Button>
      </form>
    </div>
  );
}

export function Members() {
  const { orgId } = useOutletContext<Ctx>();
  const [items, setItems] = useState<{ user?: { name?: string; email?: string }; role?: string }[]>([]);
  const [error, setError] = useState("");

  useEffect(() => {
    v1.get<{ items: { user?: { name?: string; email?: string }; role?: string }[] }>(`/v1/orgs/${orgId}/members`)
      .then((r) => setItems(r.items))
      .catch((e) => setError(message(e)));
  }, [orgId]);

  return (
    <div className="mx-auto max-w-lg p-8">
      <h1 className="mb-4 text-xl font-semibold">People</h1>
      {error && <p className="text-sm text-destructive">{error}</p>}
      <div className="divide-y divide-border rounded-lg border border-border">
        {items.map((m, i) => (
          <div key={i} className="flex items-center justify-between px-4 py-3 text-sm">
            <div>
              <div>{m.user?.name || m.user?.email}</div>
              <div className="text-xs text-muted-foreground">{m.user?.email}</div>
            </div>
            <span className="text-xs text-muted-foreground">{m.role}</span>
          </div>
        ))}
      </div>
    </div>
  );
}
