-- Built-in web analytics: the edge adds the tracker to this app's pages.
ALTER TABLE apps ADD COLUMN analytics INTEGER NOT NULL DEFAULT 0;
