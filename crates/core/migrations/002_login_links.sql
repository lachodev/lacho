-- One-time links that sign a dashboard user in. Hash only.
CREATE TABLE login_links (
    token_hash TEXT PRIMARY KEY NOT NULL,
    email TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    purpose TEXT NOT NULL CHECK (purpose IN ('signin', 'signup')),
    invite_token_hash TEXT,
    expires_at TEXT NOT NULL,
    used_at TEXT
);

CREATE INDEX idx_login_links_email ON login_links(email);
