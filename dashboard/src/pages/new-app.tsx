import { ArrowLeft, ChevronRight, FolderUp, Github, Loader2, Plus, Trash2 } from "lucide-react";
import { FormEvent, useEffect, useState } from "react";
import { useNavigate, useOutletContext } from "react-router-dom";
import type { ShellContext } from "@/components/layout/shell";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { ADDON_CATALOG, catalogEntry, catalogLabel, type AddonKind, type CatalogEntry } from "@/lib/addon-catalog";
import { folderTarGz } from "@/lib/archive";
import { v1 } from "@/lib/api";
import { message } from "@/lib/utils";

const UPLOAD_MAX = 64 * 1024 * 1024;

type Repo = { id: number; full_name: string; name: string; private: boolean; default_branch: string };
type AddonView =
  | { name: "list" }
  | { name: "add-pick" }
  | { name: "add-confirm"; entry: CatalogEntry }
  | { name: "detail"; kind: AddonKind };
type EnvRow = { id: string; key: string; value: string };

function slugify(value: string) {
  return value.toLowerCase().replace(/[^a-z0-9-]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 63);
}

const DIR_SKIP = new Set(["node_modules", ".git", "target", ".DS_Store"]);

function projectPath(path: string): string {
  const slash = path.indexOf("/");
  return slash === -1 ? path : path.slice(slash + 1);
}

function dirChoices(files: File[], ...markers: string[]): string[] {
  const dirs = new Set<string>();
  for (const file of files) {
    const path = projectPath((file.webkitRelativePath || file.name).replaceAll("\\", "/"));
    if (path.split("/").some((part) => DIR_SKIP.has(part))) continue;
    const marker = markers.find((m) => path === m || path.endsWith(`/${m}`));
    if (!marker) continue;
    dirs.add(path.slice(0, Math.max(0, path.length - marker.length - 1)) || ".");
  }
  return [...dirs].filter((dir) => dir !== ".").sort();
}

export function NewApp() {
  const { orgId } = useOutletContext<ShellContext>();
  const navigate = useNavigate();
  const [name, setName] = useState("");
  const [appId, setAppId] = useState("");
  const [touchedId, setTouchedId] = useState(false);
  const [addons, setAddons] = useState<AddonKind[]>([]);
  const [addonView, setAddonView] = useState<AddonView>({ name: "list" });
  const [envRows, setEnvRows] = useState<EnvRow[]>([]);
  const [configured, setConfigured] = useState<boolean | null>(null);
  const [connected, setConnected] = useState<boolean | null>(null);
  const [installUrl, setInstallUrl] = useState<string | null>(null);
  const [repos, setRepos] = useState<Repo[]>([]);
  const [reposPending, setReposPending] = useState(false);
  const [repoQuery, setRepoQuery] = useState("");
  const [selectedRepo, setSelectedRepo] = useState("");
  const [branch, setBranch] = useState("main");
  const [branches, setBranches] = useState<string[]>([]);
  const [root, setRoot] = useState("");
  const [autodeploy, setAutodeploy] = useState(true);
  const [source, setSource] = useState<"github" | "folder" | null>(null);
  const [files, setFiles] = useState<File[]>([]);
  const [serverDir, setServerDir] = useState("");
  const [uiDir, setUiDir] = useState("");
  const [createdId, setCreatedId] = useState("");
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);
  const githubOn = configured === true;
  const mode = githubOn ? (source ?? (connected ? "github" : "folder")) : "folder";

  useEffect(() => {
    if (!orgId) return;
    v1.get<{ configured?: boolean; connected: boolean; install_url?: string | null }>(`/v1/orgs/${orgId}/github`)
      .then(async (status) => {
        setConfigured(status.configured === true);
        setConnected(status.connected);
        setInstallUrl(status.install_url || null);
        if (!status.connected) return;
        setReposPending(true);
        const res = await v1.get<{ items: Repo[] }>(`/v1/orgs/${orgId}/github/repos`);
        setRepos(res.items);
      })
      .catch((e) => {
        setConfigured(false);
        setConnected(false);
        setError(message(e));
      })
      .finally(() => setReposPending(false));
  }, [orgId]);

  useEffect(() => {
    if (!selectedRepo || !orgId) return;
    const found = repos.find((r) => r.full_name === selectedRepo);
    if (found && !name) setName(found.name);
    if (found) setBranch(found.default_branch || "main");
    v1.get<{ items: string[] }>(`/v1/orgs/${orgId}/github/branches?repo=${encodeURIComponent(selectedRepo)}`)
      .then((res) => setBranches(res.items))
      .catch(() => setBranches([branch || "main"]));
  }, [selectedRepo]);

  function onName(value: string) {
    setName(value);
    if (!touchedId) setAppId(slugify(value));
  }

  const filtered = repos.filter((r) => r.full_name.toLowerCase().includes(repoQuery.trim().toLowerCase()));
  const hasAddon = (kind: AddonKind) => addons.includes(kind);

  async function createApp(e: FormEvent) {
    e.preventDefault();
    setError("");
    if (mode === "github" && !selectedRepo) {
      setError("Select a repository");
      return;
    }
    if (mode === "folder" && !files.length) {
      setError("Choose a folder");
      return;
    }
    const env: Record<string, string> = {};
    for (const row of envRows) {
      const key = row.key.trim();
      if (!key && !row.value) continue;
      if (!key) {
        setError("Environment variable key is required");
        return;
      }
      env[key] = row.value;
    }
    setPending(true);
    try {
      let id = createdId;
      if (!id) {
        const body: Record<string, unknown> = {
          name: name.trim(),
          id: appId.trim(),
          addons: addons.map((kind) => ({ kind })),
          server: serverDir.trim() || undefined,
          ui: uiDir.trim() || undefined,
        };
        if (mode === "github") {
          body.git = { repo: selectedRepo, branch: branch.trim() || "main", root: root.trim() || undefined, autodeploy };
          body.deploy = true;
        }
        const app = await v1.send<{ id: string }>("POST", `/v1/orgs/${orgId}/apps`, body);
        id = app.id;
        setCreatedId(id);
      }
      if (Object.keys(env).length) {
        await v1.send("PATCH", `/v1/apps/${id}/env`, { set: env });
      }
      if (mode === "folder") {
        const archive = await folderTarGz(files);
        if (archive.size > UPLOAD_MAX) {
          setError("That folder is larger than 64 MB. Deploy it with lacho deploy.");
          return;
        }
        const res = await fetch(`/api/apps/${id}/deploys/upload`, { method: "POST", body: archive, credentials: "same-origin" });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) throw new Error(data?.error?.message || "Upload failed");
      }
      navigate(`/apps/${id}/deployments`);
    } catch (err) {
      setError(message(err));
    } finally {
      setPending(false);
    }
  }

  return (
    <div className="space-y-6">
      <div>
        <h1 className="text-2xl font-semibold tracking-tight">New app</h1>
        <p className="mt-1 text-sm text-muted-foreground">{githubOn ? "Name the app, then choose a GitHub repository or a folder on this computer." : "Name the app, then choose a folder on this computer."}</p>
      </div>
      <form className="space-y-4" onSubmit={createApp}>
        {error && <p className="text-sm text-destructive">{error}</p>}
        <div className="grid items-start gap-4 lg:grid-cols-2">
          <Card>
            <CardHeader>
              <CardTitle>App</CardTitle>
              <CardDescription><code className="font-mono text-xs">app_id</code> is the subdomain slug.</CardDescription>
            </CardHeader>
            <CardContent className="space-y-4">
              <div className="space-y-2">
                <Label htmlFor="name">Name</Label>
                <Input id="name" required placeholder="Docs" value={name} onChange={(e) => onName(e.target.value)} />
              </div>
              <div className="space-y-2">
                <Label htmlFor="app_id">App ID</Label>
                <Input id="app_id" required className="font-mono" placeholder="docs" value={appId} onChange={(e) => { setTouchedId(true); setAppId(e.target.value); }} />
              </div>
            </CardContent>
          </Card>
          <Card>
            <CardHeader>
              <CardTitle>Source</CardTitle>
              <CardDescription>{githubOn ? "GitHub deploys on push. A folder deploys once from this computer." : "A folder deploys once from this computer."}</CardDescription>
            </CardHeader>
            <CardContent className="space-y-4">
              {githubOn && (
                <div className="flex gap-2">
                  <Button type="button" size="sm" variant={mode === "github" ? "default" : "outline"} onClick={() => setSource("github")}><Github className="size-4" /> GitHub</Button>
                  <Button type="button" size="sm" variant={mode === "folder" ? "default" : "outline"} onClick={() => setSource("folder")}><FolderUp className="size-4" /> Folder</Button>
                </div>
              )}
              {mode === "folder" && (
                <div className="space-y-2">
                  <Label htmlFor="folder">Project folder</Label>
                  <Input id="folder" type="file" multiple {...{ webkitdirectory: "", directory: "" }} onChange={(e) => setFiles(Array.from(e.target.files ?? []))} />
                  <p className="text-xs text-muted-foreground">{files.length ? `${files.length} files. node_modules, .git, and target are left out.` : "Up to 64 MB."}</p>
                </div>
              )}
              {mode === "github" && connected === false && (
                <div className="space-y-3">
                  <p className="text-sm text-muted-foreground">Install the Lacho GitHub App to list repos and deploy on push.</p>
                  <Button type="button" onClick={() => {
                    if (!installUrl) setError("GitHub deploy is not enabled on this workspace yet");
                    else window.location.href = installUrl;
                  }}>
                    <Github className="size-4" />
                    Install GitHub App
                  </Button>
                </div>
              )}
              {mode === "github" && connected !== false && (
                <>
                  <div className="space-y-2">
                    <Label htmlFor="repo-search">Repository</Label>
                    <Input id="repo-search" placeholder="Search…" value={repoQuery} onChange={(e) => setRepoQuery(e.target.value)} />
                    <select value={selectedRepo} onChange={(e) => setSelectedRepo(e.target.value)} className="flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-xs">
                      <option value="" disabled>{connected === null || reposPending ? "Loading…" : filtered.length ? "Select a repository" : "No repositories found"}</option>
                      {filtered.map((r) => <option key={r.id} value={r.full_name}>{r.full_name}{r.private ? " · private" : ""}</option>)}
                    </select>
                    <p className="text-xs text-muted-foreground">{reposPending ? "Loading…" : `${repos.length} repo${repos.length === 1 ? "" : "s"}`}</p>
                  </div>
                  <div className="space-y-2">
                    <Label htmlFor="branch">Branch</Label>
                    <select id="branch" value={branch} onChange={(e) => setBranch(e.target.value)} className="flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 font-mono text-sm shadow-xs">
                      {(branches.length ? branches : [branch]).map((b) => <option key={b} value={b}>{b}</option>)}
                    </select>
                  </div>
                  <div className="space-y-2">
                    <Label htmlFor="root">Source directory <span className="font-normal text-muted-foreground">(optional)</span></Label>
                    <Input id="root" className="font-mono text-xs" placeholder="apps/docs" value={root} onChange={(e) => setRoot(e.target.value)} />
                    <p className="text-xs text-muted-foreground">Empty = repo root. Monorepo: e.g. <code className="text-foreground">apps/docs</code>.</p>
                  </div>
                  <label className="flex items-start gap-2 text-sm">
                    <input type="checkbox" className="mt-0.5 size-4 rounded border" checked={autodeploy} onChange={(e) => setAutodeploy(e.target.checked)} />
                    <span>
                      Autodeploy on push
                      <span className="block text-xs text-muted-foreground">Only when files under the source directory change.</span>
                    </span>
                  </label>
                </>
              )}
            </CardContent>
          </Card>
        </div>

        <Card>
          <CardHeader>
            <CardTitle>Code</CardTitle>
            <CardDescription>Paths are directories inside the project. Leave web empty when index.html is at the project root.</CardDescription>
          </CardHeader>
          <CardContent className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-2">
              <Label htmlFor="server-dir">Server</Label>
              <Input id="server-dir" className="font-mono text-xs" list="server-dirs" placeholder="server" value={serverDir} onChange={(e) => setServerDir(e.target.value)} />
              <datalist id="server-dirs">
                {dirChoices(files, "src/main.rs").map((dir) => <option key={dir} value={dir} />)}
              </datalist>
              <p className="text-xs text-muted-foreground">The Rust program. Empty when the app is only pages.</p>
            </div>
            <div className="space-y-2">
              <Label htmlFor="ui-dir">Web</Label>
              <Input id="ui-dir" className="font-mono text-xs" list="ui-dirs" placeholder="client" value={uiDir} onChange={(e) => setUiDir(e.target.value)} />
              <datalist id="ui-dirs">
                {dirChoices(files, "package.json").map((dir) => <option key={dir} value={dir} />)}
              </datalist>
              <p className="text-xs text-muted-foreground">The web project. Empty when index.html is at the project root, or when the app is only the server.</p>
            </div>
          </CardContent>
        </Card>

        <Card>
          {addonView.name === "list" && (
            <CardHeader className="flex flex-row items-start justify-between gap-4 space-y-0">
              <div className="space-y-1.5">
                <CardTitle>Addons</CardTitle>
                <CardDescription>Durable host-managed services (databases, stores). Review before attaching.</CardDescription>
              </div>
              <Button type="button" variant="outline" size="sm" disabled={!ADDON_CATALOG.some((c) => c.available && !hasAddon(c.kind))} onClick={() => setAddonView({ name: "add-pick" })}>
                <Plus className="size-4" /> Add addon
              </Button>
            </CardHeader>
          )}
          <CardContent className="space-y-3">
            {addonView.name === "list" && (
              addons.length ? (
                <ul className="divide-y rounded-lg border">
                  {addons.map((kind) => (
                    <li key={kind}>
                      <button type="button" className="flex w-full items-center gap-3 px-3 py-2.5 text-left hover:bg-muted/40" onClick={() => setAddonView({ name: "detail", kind })}>
                        {catalogEntry(kind)?.logo && <img src={catalogEntry(kind)!.logo} alt="" className="h-7 w-7 object-contain" />}
                        <span className="min-w-0 flex-1">
                          <span className="block text-sm font-medium">{catalogLabel(kind)}</span>
                          <span className="block text-xs text-muted-foreground">{catalogEntry(kind)?.description}</span>
                        </span>
                        <ChevronRight className="size-4 text-muted-foreground" />
                      </button>
                    </li>
                  ))}
                </ul>
              ) : <p className="text-sm text-muted-foreground">No addons attached.</p>
            )}
            {addonView.name === "add-pick" && (
              <>
                <Button type="button" variant="ghost" size="sm" className="-ml-2 w-fit" onClick={() => setAddonView({ name: "list" })}><ArrowLeft className="size-4" /> Back</Button>
                <p className="text-sm font-medium">Choose an addon</p>
                <p className="text-xs text-muted-foreground">You will confirm before it is added to this app.</p>
                {ADDON_CATALOG.map((entry) => {
                  const open = entry.available && !hasAddon(entry.kind);
                  return (
                    <button key={entry.kind} type="button" disabled={!open} onClick={() => open && setAddonView({ name: "add-confirm", entry })} className={`flex w-full items-center gap-3 rounded-lg border px-3 py-2.5 text-left ${open ? "hover:border-primary/40 hover:bg-muted/40" : "cursor-not-allowed opacity-55"}`}>
                      {entry.logo ? <img src={entry.logo} alt="" className="h-7 w-7 object-contain" /> : <span className="flex h-7 w-7 items-center justify-center rounded-md bg-muted text-[10px] font-semibold uppercase text-muted-foreground">{entry.name.slice(0, 2)}</span>}
                      <span className="min-w-0 flex-1">
                        <span className="text-sm font-medium">{entry.name}</span>
                        <span className="block text-xs text-muted-foreground">{entry.description}</span>
                      </span>
                      {open && <ChevronRight className="size-4 text-muted-foreground" />}
                    </button>
                  );
                })}
              </>
            )}
            {addonView.name === "add-confirm" && (
              <>
                <Button type="button" variant="ghost" size="sm" className="-ml-2 w-fit" onClick={() => setAddonView({ name: "add-pick" })}><ArrowLeft className="size-4" /> Back</Button>
                <p className="text-sm font-medium">Attach {addonView.entry.name}?</p>
                <div className="rounded-lg border px-3 py-3 text-sm text-muted-foreground">{addonView.entry.attachWarning}</div>
                <div className="flex flex-wrap justify-end gap-2">
                  <Button type="button" variant="outline" onClick={() => setAddonView({ name: "list" })}>Cancel</Button>
                  <Button type="button" onClick={() => { setAddons((cur) => cur.includes(addonView.entry.kind) ? cur : [...cur, addonView.entry.kind]); setAddonView({ name: "list" }); }}>Attach {addonView.entry.name}</Button>
                </div>
              </>
            )}
            {addonView.name === "detail" && (
              <>
                <Button type="button" variant="ghost" size="sm" className="-ml-2 w-fit" onClick={() => setAddonView({ name: "list" })}><ArrowLeft className="size-4" /> Back</Button>
                <p className="text-sm font-medium">{catalogLabel(addonView.kind)}</p>
                <p className="text-xs text-muted-foreground">This app has not been created yet — removing only drops it from the create plan.</p>
                <Button type="button" size="sm" variant="destructive" onClick={() => { setAddons((cur) => cur.filter((k) => k !== (addonView as { kind: AddonKind }).kind)); setAddonView({ name: "list" }); }}>
                  Remove {catalogLabel(addonView.kind)}
                </Button>
              </>
            )}
          </CardContent>
        </Card>

        <Card>
          <CardHeader><CardTitle>Environment variables</CardTitle></CardHeader>
          <CardContent className="space-y-3">
            {envRows.map((row) => (
              <div key={row.id} className="flex flex-wrap items-start gap-2">
                <Input className="min-w-40 flex-1 font-mono text-xs" placeholder="KEY" value={row.key} onChange={(e) => setEnvRows((rows) => rows.map((r) => r.id === row.id ? { ...r, key: e.target.value } : r))} />
                <Input className="min-w-48 flex-[2] font-mono text-xs" placeholder="value" value={row.value} onChange={(e) => setEnvRows((rows) => rows.map((r) => r.id === row.id ? { ...r, value: e.target.value } : r))} />
                <Button type="button" variant="ghost" size="icon" onClick={() => setEnvRows((rows) => rows.filter((r) => r.id !== row.id))}><Trash2 className="size-4" /></Button>
              </div>
            ))}
            <Button type="button" variant="outline" size="sm" onClick={() => setEnvRows((rows) => [...rows, { id: crypto.randomUUID(), key: "", value: "" }])}><Plus className="size-4" /> Add variable</Button>
          </CardContent>
        </Card>

        <div className="flex gap-2">
          <Button type="submit" disabled={pending || !appId || !name || (mode === "github" ? !selectedRepo : !files.length)}>
            {pending && <Loader2 className="size-4 animate-spin" />}
            Create & deploy
          </Button>
          <Button type="button" variant="outline" onClick={() => navigate("/apps")}>Cancel</Button>
        </div>
      </form>
    </div>
  );
}
