import { Loader2 } from "lucide-react";
import { FormEvent, useEffect, useState } from "react";
import { Link, Outlet, useLocation } from "react-router-dom";
import { AppSidebar } from "@/components/layout/app-sidebar";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { request, v1, type Session } from "@/lib/api";
import { message } from "@/lib/utils";
import {
  Breadcrumb,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbList,
  BreadcrumbPage,
  BreadcrumbSeparator,
} from "@/components/ui/breadcrumb";
import { Separator } from "@/components/ui/separator";
import { SidebarInset, SidebarProvider, SidebarTrigger } from "@/components/ui/sidebar";

const LABELS: Record<string, string> = {
  deployments: "Deployments",
  logs: "Logs",
  env: "Environment",
  domains: "Domains",
  addons: "Addons",
  keys: "API keys",
  settings: "Settings",
  users: "Users",
  new: "New app",
};

export type ShellContext = { session: Session; orgId: string; onSession: () => void };

export function Shell({ session, onSession }: { session: Session; onSession: () => void }) {
  const { pathname } = useLocation();
  const orgs = session.me?.orgs ?? [];
  const org = orgs.find((o) => o.id === session.org_id) ?? orgs[0];
  const routeCrumbs = useCrumbs();
  const noOrg = orgs.length === 0;
  const showEmpty = noOrg && !pathname.startsWith("/settings");
  const crumbs = showEmpty ? [{ label: "Organization", to: "" }] : routeCrumbs;

  return (
    <SidebarProvider className="h-svh overflow-hidden">
      <AppSidebar session={session} onOrg={onSession} />
      <SidebarInset className="min-h-0 overflow-hidden">
        <header className="flex h-12 shrink-0 items-center gap-2 border-b px-4">
          <SidebarTrigger className="-ml-1" />
          <Separator orientation="vertical" className="mr-1 h-4" />
          <Breadcrumb>
            <BreadcrumbList>
              {crumbs.map((crumb, i) => (
                <span key={`${crumb.label}-${i}`} className="inline-flex items-center gap-1.5">
                  {i > 0 && <BreadcrumbSeparator />}
                  <BreadcrumbItem>
                    {i === crumbs.length - 1 || !crumb.to ? (
                      <BreadcrumbPage>{crumb.label}</BreadcrumbPage>
                    ) : (
                      <BreadcrumbLink asChild>
                        <Link to={crumb.to}>{crumb.label}</Link>
                      </BreadcrumbLink>
                    )}
                  </BreadcrumbItem>
                </span>
              ))}
            </BreadcrumbList>
          </Breadcrumb>
        </header>
        <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
          <div className="mx-auto w-[90%] py-6 md:py-8">
            {showEmpty ? (
              <NoOrganization onSession={onSession} />
            ) : (
              <Outlet context={{ session, orgId: org?.id ?? "", onSession } satisfies ShellContext} />
            )}
          </div>
        </div>
      </SidebarInset>
    </SidebarProvider>
  );
}

function NoOrganization({ onSession }: { onSession: () => void }) {
  const [name, setName] = useState("");
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);

  async function create(e: FormEvent) {
    e.preventDefault();
    setPending(true);
    setError("");
    try {
      const created = await v1.send<{ id: string }>("POST", "/v1/orgs", { name: name.trim() });
      await request("/api/org", { method: "POST", body: JSON.stringify({ org: created.id }) });
      onSession();
    } catch (err) {
      setError(message(err));
    } finally {
      setPending(false);
    }
  }

  return (
    <Card className="mx-auto max-w-md">
      <CardHeader>
        <CardTitle>No organization</CardTitle>
        <CardDescription>Create one to deploy apps. You can add more later.</CardDescription>
      </CardHeader>
      <CardContent>
        <form className="space-y-3" onSubmit={create}>
          <div className="space-y-2">
            <Label htmlFor="first-org">Name</Label>
            <Input id="first-org" value={name} onChange={(e) => setName(e.target.value)} required autoFocus />
          </div>
          {error && <p className="text-sm text-destructive">{error}</p>}
          <Button type="submit" disabled={pending || !name.trim()}>{pending && <Loader2 className="size-4 animate-spin" />} Create organization</Button>
        </form>
      </CardContent>
    </Card>
  );
}

function useCrumbs() {
  const { pathname } = useLocation();
  const [appName, setAppName] = useState("");
  const parts = pathname.split("/").filter(Boolean);
  const appId = parts[0] === "apps" && parts[1] && parts[1] !== "new" ? parts[1] : "";

  useEffect(() => {
    if (!appId) {
      setAppName("");
      return;
    }
    v1.get<{ name?: string }>(`/v1/apps/${appId}`)
      .then((app) => setAppName(app.name || appId))
      .catch(() => setAppName(appId));
  }, [appId]);

  if (parts[0] === "settings") {
    const section = parts[1] === "plugins" ? "Plugins" : parts[1] === "runtimes" ? "Runtimes" : parts[1] === "config" ? "Config" : parts[1] === "backups" ? "Backups" : "";
    const crumbs = [{ label: "Host", to: section ? "/settings" : "" }];
    if (section) crumbs.push({ label: section, to: "" });
    return crumbs;
  }
  if (parts[0] === "organization") {
    return [
      { label: "Organization", to: "/organization/settings" },
      { label: parts[1] === "users" ? "Users" : parts[1] === "agent" ? "API keys" : "Settings" },
    ];
  }
  if (parts[0] !== "apps") return [{ label: "Apps", to: "/apps" }];
  const crumbs = [{ label: "Apps", to: "/apps" }];
  if (parts[1] === "new") crumbs.push({ label: "New app", to: "" });
  else if (parts[1]) {
    crumbs.push({ label: appName || parts[1], to: parts[2] ? `/apps/${parts[1]}` : "" });
    if (parts[2]) crumbs.push({ label: LABELS[parts[2]] || parts[2], to: "" });
  }
  return crumbs;
}
