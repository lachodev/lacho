import { useEffect, useState } from "react";
import { Loader2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { v1 } from "@/lib/api";
import { message } from "@/lib/utils";

const INTERVALS = [
  { secs: 0, label: "Off" },
  { secs: 3600, label: "Every hour" },
  { secs: 21600, label: "Every 6 hours" },
  { secs: 86400, label: "Every day" },
  { secs: 604800, label: "Every week" },
];

type Item = { id: string; addons?: string[] };
type Schedule = { every_secs?: number; last_run?: string | null; keep?: number };

function when(id: string) {
  if (id.length !== 16) return id;
  return `${id.slice(0, 4)}-${id.slice(4, 6)}-${id.slice(6, 8)} ${id.slice(9, 11)}:${id.slice(11, 13)}:${id.slice(13, 15)} UTC`;
}

/** Backups for one addon, or for this server when `appId` is omitted. */
export function Backups({ appId, addon }: { appId?: string; addon?: string }) {
  const platform = !appId;
  const [configured, setConfigured] = useState<boolean | null>(null);
  const [place, setPlace] = useState("");
  const [items, setItems] = useState<Item[]>([]);
  const [every, setEvery] = useState(0);
  const [keep, setKeep] = useState(0);
  const [keepDraft, setKeepDraft] = useState("0");
  const [error, setError] = useState("");
  const [info, setInfo] = useState("");
  const [pending, setPending] = useState(false);
  const [restoreId, setRestoreId] = useState("");
  const [deleteId, setDeleteId] = useState("");

  function load() {
    const list = platform
      ? v1.get<{ items: Item[] }>("/v1/backups")
      : v1.get<{ items: Item[] }>(`/v1/apps/${appId}/backups`);
    const schedule = platform
      ? v1.get<Schedule>("/v1/backups/schedule")
      : v1.get<Schedule>(`/v1/apps/${appId}/addons/${addon}/backup`);
    Promise.all([list, schedule])
      .then(([listed, sched]) => {
        const rows = platform ? listed.items : listed.items.filter((item) => item.addons?.includes(addon ?? ""));
        setItems(rows);
        setEvery(sched.every_secs ?? 0);
        setKeep(sched.keep ?? 0);
        setKeepDraft(String(sched.keep ?? 0));
        setError("");
      })
      .catch((e) => setError(message(e)));
  }

  useEffect(() => {
    v1.get<{ backup?: string | null }>("/v1/status")
      .then((s) => {
        setConfigured(!!s.backup);
        setPlace(s.backup ?? "");
      })
      .catch(() => setConfigured(false));
  }, []);

  useEffect(() => {
    if (configured) load();
  }, [configured, appId, addon]);

  async function saveSchedule(next: number) {
    setEvery(next);
    setPending(true);
    setError("");
    setInfo("");
    try {
      const body = { every_secs: next, keep };
      if (platform) await v1.send("PUT", "/v1/backups/schedule", body);
      else await v1.send("PUT", `/v1/apps/${appId}/addons/${addon}/backup`, body);
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  async function saveKeep(next: number) {
    setKeep(next);
    setKeepDraft(String(next));
    setPending(true);
    setError("");
    setInfo("");
    try {
      const body = { every_secs: every, keep: next };
      if (platform) await v1.send("PUT", "/v1/backups/schedule", body);
      else await v1.send("PUT", `/v1/apps/${appId}/addons/${addon}/backup`, body);
      load();
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  async function create() {
    setPending(true);
    setError("");
    setInfo("");
    try {
      if (platform) await v1.send("POST", "/v1/backups");
      else await v1.send("POST", `/v1/apps/${appId}/backups`, { addon });
      load();
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  async function restore(id: string) {
    setPending(true);
    setError("");
    setInfo("");
    try {
      if (platform) {
        await v1.send("POST", `/v1/backups/${id}/restore`);
        setInfo("Restored.");
      } else {
        await v1.send("POST", `/v1/apps/${appId}/backups/${id}/restore`, { addon });
        setInfo("Restored. The next request reads these files.");
      }
      setRestoreId("");
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  async function remove(id: string) {
    setPending(true);
    setError("");
    setInfo("");
    try {
      if (platform) await v1.send("DELETE", `/v1/backups/${id}`);
      else await v1.send("DELETE", `/v1/apps/${appId}/backups/${id}`, { addon });
      setDeleteId("");
      load();
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  if (configured === false) {
    return <p className="text-sm text-muted-foreground">Set [backup].dir or [backup.s3] in lacho.toml.</p>;
  }

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center gap-2">
        <label className="text-sm text-muted-foreground" htmlFor={`backup-${addon ?? "platform"}`}>Schedule</label>
        <select
          id={`backup-${addon ?? "platform"}`}
          className="h-9 rounded-md border border-input bg-transparent px-2 text-sm"
          value={every}
          disabled={pending || configured !== true}
          onChange={(e) => saveSchedule(Number(e.target.value))}
        >
          {INTERVALS.map((item) => (
            <option key={item.secs} value={item.secs}>{item.label}</option>
          ))}
        </select>
        <label className="text-sm text-muted-foreground" htmlFor={`keep-${addon ?? "platform"}`}>Keep</label>
        <input
          id={`keep-${addon ?? "platform"}`}
          type="number"
          min={0}
          max={100}
          className="h-9 w-20 rounded-md border border-input bg-transparent px-2 text-sm"
          value={keepDraft}
          disabled={pending || configured !== true}
          onChange={(e) => setKeepDraft(e.target.value)}
          onBlur={() => {
            const next = Number(keepDraft);
            if (!Number.isInteger(next) || next < 0 || next > 100) {
              setKeepDraft(String(keep));
              return;
            }
            if (next !== keep) saveKeep(next);
          }}
        />
        <Button type="button" size="sm" variant="outline" disabled={pending || configured !== true} onClick={create}>
          {pending && <Loader2 className="size-4 animate-spin" />} Back up now
        </Button>
      </div>
      <p className="text-xs text-muted-foreground">0 keeps every backup. Any other number drops older ones.</p>
      {place && <p className="text-xs text-muted-foreground">{place}</p>}
      {error && <p className="text-sm text-destructive">{error}</p>}
      {info && <p className="text-sm text-muted-foreground">{info}</p>}
      {!items.length && <p className="text-sm text-muted-foreground">No backups yet.</p>}
      {!!items.length && (
        <ul className="divide-y rounded-lg border">
          {items.map((item) => (
            <li key={item.id} className="flex items-center justify-between gap-3 px-3 py-2 text-sm">
              <span className="font-mono text-xs">{when(item.id)}</span>
              {restoreId === item.id ? (
                <span className="flex items-center gap-2">
                  <Button type="button" size="sm" variant="destructive" disabled={pending} onClick={() => restore(item.id)}>Restore</Button>
                  <Button type="button" size="sm" variant="ghost" onClick={() => setRestoreId("")}>Cancel</Button>
                </span>
              ) : deleteId === item.id ? (
                <span className="flex items-center gap-2">
                  <Button type="button" size="sm" variant="destructive" disabled={pending} onClick={() => remove(item.id)}>Delete</Button>
                  <Button type="button" size="sm" variant="ghost" onClick={() => setDeleteId("")}>Cancel</Button>
                </span>
              ) : (
                <span className="flex items-center gap-2">
                  <Button type="button" size="sm" variant="outline" onClick={() => { setDeleteId(""); setRestoreId(item.id); }}>Restore…</Button>
                  <Button type="button" size="sm" variant="ghost" onClick={() => { setRestoreId(""); setDeleteId(item.id); }}>Delete…</Button>
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
