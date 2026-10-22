CREATE TABLE orgs (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    github_installation_id INTEGER,
    github_access_token TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

-- People who sign in to the dashboard, CLI or MCP.
CREATE TABLE users (
    id TEXT PRIMARY KEY NOT NULL,
    email TEXT NOT NULL UNIQUE COLLATE NOCASE,
    name TEXT NOT NULL DEFAULT '',
    image TEXT,
    email_verified INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

-- External sign-in identities (`github`, `google`, …) linked to a user.
CREATE TABLE identities (
    provider TEXT NOT NULL,
    subject TEXT NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (provider, subject)
);

CREATE INDEX idx_identities_user ON identities(user_id);

-- Bearer sessions (`lacho_ses_…`). Hash only.
CREATE TABLE sessions (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash TEXT NOT NULL UNIQUE,
    user_agent TEXT,
    ip TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_seen_at TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT NOT NULL
);

CREATE INDEX idx_sessions_user ON sessions(user_id);

CREATE TABLE members (
    org_id TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'member', 'viewer')),
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (org_id, user_id)
);

CREATE INDEX idx_members_user ON members(user_id);

-- Pending org invitations. The token is mailed or shared once; hash only.
CREATE TABLE invites (
    id TEXT PRIMARY KEY NOT NULL,
    org_id TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    email TEXT NOT NULL COLLATE NOCASE,
    role TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'member', 'viewer')),
    token_hash TEXT NOT NULL UNIQUE,
    invited_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT NOT NULL,
    accepted_at TEXT
);

CREATE INDEX idx_invites_org ON invites(org_id);

CREATE TABLE apps (
    id TEXT PRIMARY KEY NOT NULL,
    org_id TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    app_id TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending_deploy',
    current_deploy_id TEXT,
    limits_json TEXT,
    public_host TEXT,
    static_routes TEXT,
    git_provider TEXT,
    git_repo TEXT,
    git_branch TEXT,
    git_root TEXT,
    git_autodeploy INTEGER NOT NULL DEFAULT 1,
    git_webhook_secret TEXT,
    env_key TEXT,
    -- `system`: declared in lacho.toml (the dashboard). Cannot be deleted,
    -- renamed or moved through the API.
    kind TEXT NOT NULL DEFAULT 'guest' CHECK (kind IN ('guest', 'system')),
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    -- Directories inside the project, set when the app is added. Null means that half is absent.
    server_dir TEXT,
    ui_dir TEXT
);

CREATE INDEX idx_apps_org ON apps(org_id);
CREATE INDEX idx_apps_git_repo ON apps(git_provider, git_repo);

CREATE TABLE deploys (
    id TEXT PRIMARY KEY NOT NULL,
    app_id TEXT NOT NULL REFERENCES apps(app_id) ON DELETE CASCADE,
    status TEXT NOT NULL,
    source TEXT NOT NULL,
    artifact_path TEXT,
    error_message TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    finished_at TEXT
);

CREATE INDEX idx_deploys_app ON deploys(app_id);

-- One queued/building deploy per app.
CREATE UNIQUE INDEX deploys_one_open_per_app
    ON deploys(app_id)
    WHERE status IN ('queued', 'building');

CREATE TABLE app_domains (
    id TEXT PRIMARY KEY NOT NULL,
    app_id TEXT NOT NULL REFERENCES apps(app_id) ON DELETE CASCADE,
    hostname TEXT NOT NULL,
    status TEXT NOT NULL,
    last_error TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    verified_at TEXT
);

CREATE INDEX idx_app_domains_app ON app_domains(app_id);

-- One live binding per hostname; pending/failed do not squat.
CREATE UNIQUE INDEX app_domains_hostname_active
    ON app_domains(hostname) WHERE status = 'active';

CREATE UNIQUE INDEX app_domains_app_hostname
    ON app_domains(app_id, hostname);

CREATE TABLE app_certs (
    id TEXT PRIMARY KEY NOT NULL,
    hostname TEXT NOT NULL UNIQUE,
    app_id TEXT REFERENCES apps(app_id) ON DELETE CASCADE,
    issuer TEXT NOT NULL,              -- self_signed | acme
    cert_pem TEXT NOT NULL,
    key_pem TEXT NOT NULL,
    not_before TEXT NOT NULL,
    not_after TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    renewed_at TEXT
);

CREATE INDEX idx_app_certs_app ON app_certs(app_id);

-- API keys (`lacho_key_…`). Org-wide when `app_id` is NULL, else limited to
-- one app. `scopes` is a JSON array; `*` grants everything. Hash only.
CREATE TABLE keys (
    id TEXT PRIMARY KEY NOT NULL,
    org_id TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    app_id TEXT REFERENCES apps(app_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    token_prefix TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    scopes TEXT NOT NULL,
    created_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_used_at TEXT,
    expires_at TEXT,
    revoked_at TEXT
);

CREATE INDEX idx_keys_org ON keys(org_id);

-- One-off commands run in the app's guest (`lacho run`).
CREATE TABLE runs (
    id TEXT PRIMARY KEY NOT NULL,
    org_id TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    app_id TEXT NOT NULL REFERENCES apps(app_id) ON DELETE CASCADE,
    status TEXT NOT NULL, -- queued | running | succeeded | failed
    command TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT '',
    exit_code INTEGER,
    log TEXT,
    error_message TEXT,
    created_at TEXT NOT NULL,
    finished_at TEXT
);

CREATE INDEX runs_app_created ON runs(app_id, created_at DESC);

CREATE UNIQUE INDEX runs_one_open_per_app
    ON runs(app_id)
    WHERE status IN ('queued', 'running');

-- Neutral usage limits for an org or an app. `limits_json` is a runtime
-- `UsageLimits`; a missing field means unlimited. `locked` limits can only be
-- changed by the operator or a plugin, not by org members.
CREATE TABLE limits (
    scope TEXT NOT NULL CHECK (scope IN ('org', 'app')),
    scope_id TEXT NOT NULL,
    limits_json TEXT NOT NULL DEFAULT '{}',
    locked INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (scope, scope_id)
);
