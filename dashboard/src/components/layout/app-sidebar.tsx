import { ChevronDown, LayoutDashboard, LogOut, Monitor, Moon, Settings, Sun } from "lucide-react";
import { useEffect, useState } from "react";
import { NavLink, useLocation, useNavigate } from "react-router-dom";
import { request, v1, type Session } from "@/lib/api";
import { bytes } from "@/lib/utils";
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
  const [apps, setApps] = useState<number | null>(null);
  const [warm, setWarm] = useState<number | null>(null);

  useEffect(() => {
    if (!org) return;
    v1.get<{ items: unknown[] }>(`/v1/orgs/${org.id}/apps`).then((r) => setApps(r.items.length)).catch(() => setApps(null));
    v1.get<{ totals?: { memory_bytes?: number } }>(`/v1/orgs/${org.id}/usage`)
      .then((u) => setWarm(u.totals?.memory_bytes ?? 0))
      .catch(() => setWarm(null));
  }, [org]);

  async function selectOrg(id: string) {
    if (id === org?.id) return;
    await request("/api/org", { method: "POST", body: JSON.stringify({ org: id }) });
    onOrg();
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
                  <span className="truncate font-semibold">{org?.name || "Organization"}</span>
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
                <DropdownMenuItem onSelect={() => navigate("/organization/settings")}>
                  <Settings className="size-4" />
                  Organization settings
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          </SidebarMenuItem>
        </SidebarMenu>
      </SidebarHeader>
      <SidebarContent>
        <SidebarGroup>
          <SidebarGroupLabel>Workspace</SidebarGroupLabel>
          <SidebarGroupContent>
            <SidebarMenu>
              <SidebarMenuItem>
                <SidebarMenuButton asChild tooltip="Apps" isActive={pathname.startsWith("/apps")}>
                  <NavLink to="/apps">
                    <LayoutDashboard />
                    <span>Apps</span>
                  </NavLink>
                </SidebarMenuButton>
              </SidebarMenuItem>
              <SidebarMenuItem>
                <SidebarMenuButton asChild tooltip="Organization" isActive={pathname.startsWith("/organization")}>
                  <NavLink to="/organization/settings">
                    <Settings />
                    <span>Organization</span>
                  </NavLink>
                </SidebarMenuButton>
              </SidebarMenuItem>
            </SidebarMenu>
          </SidebarGroupContent>
        </SidebarGroup>
      </SidebarContent>
      <SidebarFooter>
        <SidebarGroup className="group-data-[collapsible=icon]:hidden p-0">
          <SidebarGroupLabel>Usage</SidebarGroupLabel>
          <SidebarGroupContent>
            <div className="space-y-3 px-2">
              <Meter label="Apps" value={apps == null ? "—" : String(apps)} />
              <Meter label="Warm RAM" value={warm == null ? "—" : bytes(warm)} />
            </div>
          </SidebarGroupContent>
        </SidebarGroup>
        <SidebarSeparator />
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

function Meter({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex items-baseline justify-between gap-2 text-xs">
      <span className="text-sidebar-foreground/70">{label}</span>
      <span className="truncate font-mono text-[11px] text-sidebar-foreground">{value}</span>
    </div>
  );
}
