PRAGMA application_id = 0x52414731;
-- Read-only snapshots retain the v1 query format. Live databases use v2
-- so older writers cannot assume a URL identifies a single document.
PRAGMA user_version = 1;

CREATE TABLE metadata (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    signature TEXT NOT NULL,
    dimension INTEGER
);
CREATE TABLE files (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL,
    digest TEXT NOT NULL
);
CREATE INDEX files_path ON files(path);
CREATE TABLE chunks (
    id INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files ON DELETE CASCADE,
    location TEXT NOT NULL,
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    text TEXT NOT NULL,
    embedding BLOB
);
CREATE INDEX chunks_file ON chunks(file_id);

-- Chunks are immutable. Replacing a file deletes its old chunks first.
CREATE VIRTUAL TABLE terms USING fts5(text, content='chunks', content_rowid='id');
CREATE TRIGGER chunks_insert AFTER INSERT ON chunks BEGIN
    INSERT INTO terms(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER chunks_delete AFTER DELETE ON chunks BEGIN
    INSERT INTO terms(terms, rowid, text) VALUES ('delete', old.id, old.text);
END;
