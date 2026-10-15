export type AddonKind = "sqlite" | "postgres" | "valkey";

export type CatalogEntry = {
  kind: AddonKind;
  name: string;
  description: string;
  attachWarning: string;
  detachWarning: string;
  available: boolean;
  logo?: string;
};

export const ADDON_CATALOG: CatalogEntry[] = [
  {
    kind: "sqlite",
    name: "SQLite",
    description: "SQLite database for this app.",
    attachWarning: "Attaches a SQLite database to this app. Tables and rows stay until you remove the addon.",
    detachWarning: "This is irreversible. All data will be lost.",
    available: true,
    logo: "/brand/sqlite.svg",
  },
  {
    kind: "postgres",
    name: "Postgres",
    description: "Postgres database for this app.",
    attachWarning: "Attaches a Postgres database to this app. Tables stay until you remove the addon.",
    detachWarning: "This is irreversible. All data will be lost.",
    available: true,
  },
  {
    kind: "valkey",
    name: "Valkey (Redis-compatible)",
    description: "In-memory key-value store for caching and state.",
    attachWarning: "Attaches a Valkey instance to this app. Data stays until you remove the addon.",
    detachWarning: "This is irreversible. All data will be lost.",
    available: true,
  },
];

export function catalogEntry(kind: string) {
  return ADDON_CATALOG.find((c) => c.kind === kind);
}

export function catalogLabel(kind: string) {
  return catalogEntry(kind)?.name ?? kind;
}
