import { KeyRound, Loader2, Settings, Trash2, Users } from "lucide-react";
import { FormEvent, useEffect, useState } from "react";
import { NavLink, useOutletContext } from "react-router-dom";
import type { ShellContext } from "@/components/layout/shell";
import {
  AlertDialog, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { request, v1 } from "@/lib/api";
import { cn, message } from "@/lib/utils";

function Manage({ children }: { children: React.ReactNode }) {
  const item = ({ isActive }: { isActive: boolean }) =>
    cn("flex items-center gap-2 whitespace-nowrap rounded-md px-2 py-2 text-sm hover:bg-accent", isActive && "bg-accent font-medium");
  return (
    <Card className="w-full gap-0 py-0 text-sm">
      <CardContent className="p-0">
        <div className="flex gap-2 overflow-x-auto border-b p-4 md:hidden">
          <NavLink to="/organization/settings" className={item}><Settings className="size-4" /> Settings</NavLink>
          <NavLink to="/organization/users" className={item}><Users className="size-4" /> Users</NavLink>
          <NavLink to="/organization/agent" className={item}><KeyRound className="size-4" /> API keys</NavLink>
        </div>
        <div className="flex flex-col md:flex-row">
          <div className="hidden shrink-0 border-r p-4 md:block md:w-44">
            <div className="flex flex-col gap-3">
              <NavLink to="/organization/settings" className={item}><Settings className="size-4" /> Settings</NavLink>
              <NavLink to="/organization/users" className={item}><Users className="size-4" /> Users</NavLink>
              <NavLink to="/organization/agent" className={item}><KeyRound className="size-4" /> API keys</NavLink>
            </div>
          </div>
          <div className="min-w-0 flex-1 p-6">{children}</div>
        </div>
      </CardContent>
    </Card>
  );
}

export function OrgSettings() {
  const { session, orgId } = useOutletContext<ShellContext>();
  const org = session.me?.orgs?.find((o) => o.id === orgId);
  const [name, setName] = useState(org?.name ?? "");
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);
  const [open, setOpen] = useState(false);
  const [confirm, setConfirm] = useState("");
  const [deleteError, setDeleteError] = useState("");
  const [deleting, setDeleting] = useState(false);

  useEffect(() => { if (org?.name) setName(org.name); }, [org?.name]);

  async function save(e: FormEvent) {
    e.preventDefault();
    setPending(true);
    setError("");
    try {
      await v1.send("PATCH", `/v1/orgs/${orgId}`, { name: name.trim() });
    } catch (err) {
      setError(message(err));
    } finally {
      setPending(false);
    }
  }

  async function remove() {
    setDeleting(true);
    setDeleteError("");
    try {
      await v1.send("DELETE", `/v1/orgs/${orgId}`);
      const next = (session.me?.orgs ?? []).find((item) => item.id !== orgId);
      await request("/api/org", { method: "POST", body: JSON.stringify({ org: next?.id ?? "" }) });
      window.location.assign("/apps");
    } catch (err) {
      setDeleteError(message(err));
    } finally {
      setDeleting(false);
    }
  }

  return (
    <Manage>
      <div className="space-y-6">
        <div>
          <h2 className="text-xl font-semibold">Settings</h2>
          <p className="mt-1 text-sm text-muted-foreground">Rename or delete this organization.</p>
        </div>
        <form className="space-y-4" onSubmit={save}>
          <div className="space-y-2">
            <Label htmlFor="organizationName">Organization name</Label>
            <Input id="organizationName" value={name} onChange={(e) => setName(e.target.value)} disabled={pending} />
            {error && <p className="text-sm text-destructive">{error}</p>}
          </div>
          <div className="flex justify-end">
            <Button type="submit" size="sm" disabled={pending}>{pending && <Loader2 className="size-4 animate-spin" />} Update</Button>
          </div>
        </form>
        <Card className="border-destructive/40">
          <CardHeader>
            <CardTitle>Danger zone</CardTitle>
            <CardDescription>Permanently delete this organization and its apps.</CardDescription>
          </CardHeader>
          <CardContent>
            <Button variant="destructive" onClick={() => setOpen(true)}><Trash2 className="size-4" /> Delete organization</Button>
            <AlertDialog open={open} onOpenChange={setOpen}>
              <AlertDialogContent>
                <AlertDialogHeader>
                  <AlertDialogTitle>Delete organization</AlertDialogTitle>
                  <AlertDialogDescription>
                    This permanently deletes <span className="font-medium text-foreground">{org?.name}</span> and its apps. This cannot be undone. Type the organization name to confirm.
                  </AlertDialogDescription>
                </AlertDialogHeader>
                <div className="space-y-2">
                  <Label htmlFor="delete-org-confirm">Organization name</Label>
                  <Input id="delete-org-confirm" placeholder={org?.name} value={confirm} onChange={(e) => setConfirm(e.target.value)} />
                  {deleteError && <p className="text-sm text-destructive">{deleteError}</p>}
                </div>
                <AlertDialogFooter>
                  <AlertDialogCancel>Cancel</AlertDialogCancel>
                  <Button variant="destructive" disabled={confirm !== (org?.name || "") || deleting} onClick={remove}>{deleting && <Loader2 className="size-4 animate-spin" />} Delete organization</Button>
                </AlertDialogFooter>
              </AlertDialogContent>
            </AlertDialog>
          </CardContent>
        </Card>
      </div>
    </Manage>
  );
}

type OrgKey = { id: string; app_id?: string | null; name: string; prefix: string; scopes: string[]; created_at: string; last_used_at?: string | null };

export function OrgAgent() {
  const { orgId } = useOutletContext<ShellContext>();
  const [name, setName] = useState("Agent");
  const [keys, setKeys] = useState<OrgKey[] | null>(null);
  const [created, setCreated] = useState<{ name: string; token: string } | null>(null);
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);
  const [revoking, setRevoking] = useState("");
  const origin = window.location.origin;

  function load() {
    if (!orgId) return;
    v1.get<{ items: OrgKey[] }>(`/v1/orgs/${orgId}/keys`)
      .then((r) => setKeys(r.items))
      .catch((e) => setError(message(e)));
  }
  useEffect(load, [orgId]);

  async function create(e: FormEvent) {
    e.preventDefault();
    setPending(true);
    setError("");
    setCreated(null);
    try {
      const reply = await v1.send<{ token?: string; key?: OrgKey }>("POST", `/v1/orgs/${orgId}/keys`, { name: name.trim() });
      if (!reply.token) throw new Error("The key was created but no token came back. Revoke it and try again.");
      setCreated({ name: reply.key?.name ?? name.trim(), token: reply.token });
      load();
    } catch (err) {
      setError(message(err));
    } finally {
      setPending(false);
    }
  }

  async function revoke(key: OrgKey) {
    setRevoking(key.id);
    setError("");
    try {
      await v1.send("DELETE", `/v1/keys/${key.id}`);
      load();
    } catch (err) {
      setError(message(err));
    } finally {
      setRevoking("");
    }
  }

  const token = created?.token ?? "";
  const config = token
    ? JSON.stringify({ mcpServers: { lacho: { url: `${origin}/v1/mcp`, headers: { Authorization: `Bearer ${token}` } } } }, null, 2)
    : "";

  return (
    <Manage>
      <div className="space-y-6">
        <div>
          <h2 className="text-xl font-semibold">API keys</h2>
          <p className="mt-1 text-sm text-muted-foreground">A key lets an agent (over MCP) or the lacho CLI act on this organization with full access. The token is shown once, when the key is created.</p>
        </div>
        <form className="space-y-4" onSubmit={create}>
          <div className="space-y-2">
            <Label htmlFor="agent-key-name">Key name</Label>
            <Input id="agent-key-name" value={name} onChange={(e) => setName(e.target.value)} disabled={pending} required />
          </div>
          <div className="flex justify-end">
            <Button type="submit" size="sm" disabled={pending || !name.trim()}>{pending && <Loader2 className="size-4 animate-spin" />} Create key</Button>
          </div>
        </form>
        {error && <p className="text-sm text-destructive">{error}</p>}
        {created && (
          <div className="space-y-3 rounded-lg border border-primary/40 p-4">
            <p className="text-sm font-medium">Key “{created.name}” saved. Copy the token now: it is not shown again.</p>
            <pre className="overflow-x-auto rounded-md border bg-muted p-3 font-mono text-xs">{token}</pre>
            <p className="text-sm text-muted-foreground">MCP client config:</p>
            <pre className="overflow-x-auto rounded-md border bg-muted p-3 font-mono text-xs">{config}</pre>
            <p className="text-sm text-muted-foreground">Or the CLI:</p>
            <pre className="overflow-x-auto rounded-md border bg-muted p-3 font-mono text-xs">{`LACHO_URL=${origin}\nLACHO_TOKEN=${token} lacho mcp`}</pre>
            <div className="flex justify-end">
              <Button type="button" size="sm" variant="ghost" onClick={() => setCreated(null)}>Done</Button>
            </div>
          </div>
        )}
        <div className="space-y-2">
          <h3 className="text-sm font-medium">Keys</h3>
          {keys === null && !error && <p className="text-sm text-muted-foreground">Loading…</p>}
          {keys?.length === 0 && <p className="text-sm text-muted-foreground">No keys yet.</p>}
          {!!keys?.length && (
            <ul className="divide-y rounded-lg border">
              {keys.map((key) => (
                <li key={key.id} className="flex flex-wrap items-center gap-2 px-3 py-2.5">
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-sm font-medium">{key.name}</span>
                      {key.app_id && <span className="rounded-full bg-muted px-2 py-0.5 font-mono text-[11px] text-muted-foreground">app {key.app_id}</span>}
                      {key.scopes.map((s) => <span key={s} className="rounded-full bg-muted px-2 py-0.5 font-mono text-[11px] text-muted-foreground">{s}</span>)}
                    </div>
                    <p className="mt-0.5 font-mono text-xs text-muted-foreground">
                      {key.prefix}… · created {key.created_at} · {key.last_used_at ? `last used ${key.last_used_at}` : "never used"}
                    </p>
                  </div>
                  <Button type="button" size="sm" variant="ghost" className="text-destructive" disabled={revoking === key.id} onClick={() => revoke(key)}>
                    {revoking === key.id ? <Loader2 className="size-3.5 animate-spin" /> : <Trash2 className="size-3.5" />} Revoke
                  </Button>
                </li>
              ))}
            </ul>
          )}
        </div>
      </div>
    </Manage>
  );
}

export function OrgUsers() {
  const { orgId } = useOutletContext<ShellContext>();
  const [items, setItems] = useState<{ user?: { name?: string; email?: string }; role?: string }[]>([]);
  const [error, setError] = useState("");
  const [pending, setPending] = useState(true);

  useEffect(() => {
    if (!orgId) return;
    v1.get<{ items: typeof items }>(`/v1/orgs/${orgId}/members`)
      .then((r) => setItems(r.items))
      .catch((e) => setError(message(e)))
      .finally(() => setPending(false));
  }, [orgId]);

  return (
    <Manage>
      <div className="space-y-4">
        <div>
          <h2 className="text-xl font-semibold">Users</h2>
          <p className="mt-1 text-sm text-muted-foreground">People in this organization. Invites are not available yet.</p>
        </div>
        {error && <p className="text-sm text-destructive">{error}</p>}
        <div className="overflow-hidden rounded-lg border">
          <table className="w-full text-sm">
            <thead className="bg-muted/50 text-left text-muted-foreground">
              <tr>
                <th className="px-4 py-2 font-medium">User</th>
                <th className="px-4 py-2 font-medium">Role</th>
              </tr>
            </thead>
            <tbody>
              {pending && !items.length && <tr><td colSpan={2} className="px-4 py-8 text-center text-muted-foreground">Loading…</td></tr>}
              {!pending && !items.length && <tr><td colSpan={2} className="px-4 py-8 text-center text-muted-foreground">No users found.</td></tr>}
              {items.map((member, i) => {
                const label = member.user?.name || member.user?.email || "U";
                const role = member.role ? member.role.charAt(0).toUpperCase() + member.role.slice(1) : "Member";
                return (
                  <tr key={i} className="border-t">
                    <td className="px-4 py-3">
                      <div className="flex items-center gap-3">
                        <div className="flex size-8 items-center justify-center rounded-full bg-muted text-sm font-medium">{label.charAt(0).toUpperCase()}</div>
                        <div>
                          <div className="font-medium">{member.user?.name || member.user?.email}</div>
                          <div className="text-muted-foreground">{member.user?.email}</div>
                        </div>
                      </div>
                    </td>
                    <td className="px-4 py-3"><span className="rounded-md bg-secondary px-2 py-0.5 text-xs font-medium text-secondary-foreground">{role}</span></td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </div>
    </Manage>
  );
}
