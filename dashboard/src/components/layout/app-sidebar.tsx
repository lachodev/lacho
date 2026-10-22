import { ChevronDown, LayoutDashboard, Loader2, LogOut, Monitor, Moon, Plus, Server, Settings, Sun } from "lucide-react";
import { FormEvent, useState } from "react";
import { NavLink, useLocation, useNavigate } from "react-router-dom";
import { request, v1, type Session } from "@/lib/api";
import { message } from "@/lib/utils";
import {
  AlertDialog, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import {
  Sidebar,
  SidebarContent,
  SidebarFooter,
  SidebarGroup,
  SidebarGroupContent,
  SidebarGroupLabel,
  SidebarHeader,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  SidebarRail,
  SidebarSeparator,
} from "@/components/ui/sidebar";

type Theme = "auto" | "light" | "dark";
const order: Theme[] = ["auto", "light", "dark"];
const labels: Record<Theme, string> = { auto: "System theme", light: "Light theme", dark: "Dark theme" };

function currentTheme(): Theme {
  const value = localStorage.getItem("lacho-theme") as Theme | null;
  return value && order.includes(value) ? value : "auto";
}

function applyTheme(next: Theme) {
  localStorage.setItem("lacho-theme", next);
  const dark = next === "dark" || (next !== "light" && matchMedia("(prefers-color-scheme: dark)").matches);
  document.documentElement.classList.toggle("dark", dark);
}

export function AppSidebar({ session, onOrg }: { session: Session; onOrg: () => void }) {
  const navigate = useNavigate();
  const { pathname } = useLocation();
  const orgs = session.me?.orgs ?? [];
  const org = orgs.find((o) => o.id === session.org_id) ?? orgs[0];
  const [theme, setTheme] = useState<Theme>(currentTheme);
  const [createOpen, setCreateOpen] = useState(false);
  const [orgName, setOrgName] = useState("");
  const [createError, setCreateError] = useState("");
  const [creating, setCreating] = useState(false);

  async function selectOrg(id: string) {
    if (id === org?.id) return;
    await request("/api/org", { method: "POST", body: JSON.stringify({ org: id }) });
    onOrg();
  }

  async function createOrg(e: FormEvent) {
    e.preventDefault();
    setCreating(true);
    setCreateError("");
    try {
      const created = await v1.send<{ id: string }>("POST", "/v1/orgs", { name: orgName.trim() });
      await request("/api/org", { method: "POST", body: JSON.stringify({ org: created.id }) });
      setCreateOpen(false);
      setOrgName("");
      navigate("/apps");
      onOrg();
    } catch (err) {
      setCreateError(message(err));
    } finally {
      setCreating(false);
    }
  }

  async function signOut() {
    await request("/api/auth/logout", { method: "POST" });
    navigate("/login");
    location.reload();
  }

  function cycleTheme() {
    const next = order[(order.indexOf(theme) + 1) % order.length];
    setTheme(next);
    applyTheme(next);
  }

  const ThemeIcon = theme === "light" ? Sun : theme === "dark" ? Moon : Monitor;
  const initial = (org?.name || "O").charAt(0).toUpperCase();
  const onHost = pathname.startsWith("/settings");

  return (
    <Sidebar collapsible="icon">
      <SidebarHeader>
        <SidebarMenu>
          <SidebarMenuItem>
            <SidebarMenuButton size="lg" asChild tooltip="Lacho">
              <NavLink to="/apps">
                <img src="/brand/lacho-mark-128.png" alt="" className="size-7 shrink-0" />
                <span className="truncate font-semibold tracking-tight">Lacho</span>
              </NavLink>
            </SidebarMenuButton>
          </SidebarMenuItem>
        </SidebarMenu>
        <SidebarGroupLabel className="mt-1 px-2">Organization</SidebarGroupLabel>
            <SidebarMenu>
              <SidebarMenuItem>
                <DropdownMenu>
                  <DropdownMenuTrigger asChild>
                    <SidebarMenuButton
                      size="lg"
                      className="data-[state=open]:bg-sidebar-accent data-[state=open]:text-sidebar-accent-foreground"
                    >
                      <span className="flex size-8 shrink-0 items-center justify-center rounded-lg bg-primary text-sm font-semibold text-primary-foreground">
                        {initial}
                      </span>
                      <span className="truncate font-semibold">{org?.name || "No organization"}</span>
                      <ChevronDown className="ml-auto" />
                    </SidebarMenuButton>
                  </DropdownMenuTrigger>
                  <DropdownMenuContent className="min-w-56" side="right" align="start">
                    <DropdownMenuLabel>Organizations</DropdownMenuLabel>
                    <DropdownMenuSeparator />
                    {orgs.map((item) => (
                      <DropdownMenuItem key={item.id} onSelect={() => selectOrg(item.id)}>
                        <span className="truncate font-medium">{item.name}</span>
                      </DropdownMenuItem>
                    ))}
                    <DropdownMenuSeparator />
                    <DropdownMenuItem onSelect={() => setCreateOpen(true)}>
                      <Plus className="size-4" />
                      New organization
                    </DropdownMenuItem>
                    {org && (
                      <DropdownMenuItem onSelect={() => navigate("/organization/settings")}>
                        <Settings className="size-4" />
                        Organization settings
                      </DropdownMenuItem>
                    )}
                  </DropdownMenuContent>
                </DropdownMenu>
                <AlertDialog open={createOpen} onOpenChange={setCreateOpen}>
                  <AlertDialogContent>
                    <form onSubmit={createOrg}>
                      <AlertDialogHeader>
                        <AlertDialogTitle>New organization</AlertDialogTitle>
                        <AlertDialogDescription>You become the owner. You can create as many as you need.</AlertDialogDescription>
                      </AlertDialogHeader>
                      <div className="space-y-2 py-2">
                        <Label htmlFor="new-org-name">Name</Label>
                        <Input id="new-org-name" value={orgName} onChange={(e) => setOrgName(e.target.value)} required autoFocus />
                        {createError && <p className="text-sm text-destructive">{createError}</p>}
                      </div>
                      <AlertDialogFooter>
                        <AlertDialogCancel type="button">Cancel</AlertDialogCancel>
                        <Button type="submit" disabled={creating || !orgName.trim()}>{creating && <Loader2 className="size-4 animate-spin" />} Create</Button>
                      </AlertDialogFooter>
                    </form>
                  </AlertDialogContent>
                </AlertDialog>
              </SidebarMenuItem>
            </SidebarMenu>
      </SidebarHeader>
      <SidebarContent>
        <SidebarGroup>
          <SidebarGroupLabel>Workspace</SidebarGroupLabel>
          <SidebarGroupContent>
            <SidebarMenu>
              {org && (
                <SidebarMenuItem>
                  <SidebarMenuButton asChild tooltip="Apps" isActive={pathname.startsWith("/apps")}>
                    <NavLink to="/apps">
                      <LayoutDashboard />
                      <span>Apps</span>
                    </NavLink>
                  </SidebarMenuButton>
                </SidebarMenuItem>
              )}
            </SidebarMenu>
          </SidebarGroupContent>
        </SidebarGroup>
        <SidebarGroup>
          <SidebarGroupLabel>Server</SidebarGroupLabel>
          <SidebarGroupContent>
            <SidebarMenu>
              <SidebarMenuItem>
                <SidebarMenuButton asChild tooltip="Host" isActive={onHost}>
                  <NavLink to="/settings">
                    <Server />
                    <span>Host</span>
                  </NavLink>
                </SidebarMenuButton>
              </SidebarMenuItem>
            </SidebarMenu>
          </SidebarGroupContent>
        </SidebarGroup>
      </SidebarContent>
      <SidebarFooter>
        <SidebarMenu>
          <SidebarMenuItem>
            <SidebarMenuButton tooltip="Theme" className="text-muted-foreground" onClick={cycleTheme}>
              <ThemeIcon />
              <span>{labels[theme]}</span>
            </SidebarMenuButton>
          </SidebarMenuItem>
        </SidebarMenu>
        <SidebarSeparator />
        <SidebarMenu>
          <SidebarMenuItem>
            <SidebarMenuButton tooltip="Sign out" className="text-muted-foreground" onClick={signOut}>
              <LogOut />
              <span className="truncate">{session.me?.user?.email || "Sign out"}</span>
            </SidebarMenuButton>
          </SidebarMenuItem>
        </SidebarMenu>
      </SidebarFooter>
      <SidebarRail />
    </Sidebar>
  );
}

