import { useEffect, useState } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter, Navigate, Route, Routes, useLocation } from "react-router-dom";
import { Shell } from "@/components/layout/shell";
import { session as loadSession, type Session } from "@/lib/api";
import { Login, Setup, Verify } from "@/pages/auth";
import { Addons, AppLayout, Deployments, Domains, Environment, Keys, Logs, Overview, Settings } from "@/pages/app";
import { Apps } from "@/pages/apps";
import { Host, HostAnalytics, HostBackups, HostConfig, HostOverview, HostPlugins, HostRuntimes } from "@/pages/host";
import { NewApp } from "@/pages/new-app";
import { Analytics } from "@/pages/analytics";
import { OrgAgent, OrgSettings, OrgUsers } from "@/pages/organization";

function Gate() {
  const [session, setSession] = useState<Session | null>(null);
  const [tick, setTick] = useState(0);
  const location = useLocation();

  useEffect(() => {
    loadSession().then(setSession).catch(() => setSession({ authenticated: false, setup_needed: false }));
  }, [location.pathname, tick]);

  if (!session) return <p className="p-8 text-sm text-muted-foreground">Loading…</p>;

  const path = location.pathname;
  if (session.setup_needed && path !== "/setup" && !path.startsWith("/login")) return <Navigate to="/setup" replace />;
  if (!session.setup_needed && path === "/setup") return <Navigate to="/login" replace />;
  if (!session.authenticated && path !== "/login" && !path.startsWith("/login/") && path !== "/setup") return <Navigate to="/login" replace />;
  if (session.authenticated && (path === "/login" || path === "/setup")) return <Navigate to="/apps" replace />;

  return (
    <Routes>
      <Route path="/setup" element={<Setup />} />
      <Route path="/login" element={<Login />} />
      <Route path="/login/verify" element={<Verify />} />
      <Route element={<Shell session={session} onSession={() => setTick((n) => n + 1)} />}>
        <Route path="/apps" element={<Apps />} />
        <Route path="/settings" element={<Host />}>
          <Route index element={<HostOverview />} />
          <Route path="runtimes" element={<HostRuntimes />} />
          <Route path="plugins" element={<HostPlugins />} />
          <Route path="config" element={<HostConfig />} />
          <Route path="backups" element={<HostBackups />} />
          <Route path="analytics" element={<HostAnalytics />} />
        </Route>
        <Route path="/apps/new" element={<NewApp />} />
        <Route path="/apps/:appId" element={<AppLayout />}>
          <Route index element={<Overview />} />
          <Route path="analytics/*" element={<Analytics />} />
          <Route path="deployments" element={<Deployments />} />
          <Route path="logs" element={<Logs />} />
          <Route path="env" element={<Environment />} />
          <Route path="domains" element={<Domains />} />
          <Route path="addons" element={<Addons />} />
          <Route path="keys" element={<Keys />} />
          <Route path="settings" element={<Settings />} />
        </Route>
        <Route path="/organization" element={<Navigate to="/organization/settings" replace />} />
        <Route path="/organization/settings" element={<OrgSettings />} />
        <Route path="/organization/users" element={<OrgUsers />} />
        <Route path="/organization/agent" element={<OrgAgent />} />
        <Route path="*" element={<Navigate to="/apps" replace />} />
      </Route>
    </Routes>
  );
}

createRoot(document.getElementById("root")!).render(
  <BrowserRouter>
    <Gate />
  </BrowserRouter>,
);
