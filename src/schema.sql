CREATE TABLE IF NOT EXISTS live_op (
 seq INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, time TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
 kind TEXT NOT NULL, author TEXT NOT NULL, device TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS live_blob (hash TEXT PRIMARY KEY, compressed BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS live_head (
 path BLOB PRIMARY KEY, hash TEXT NOT NULL REFERENCES live_blob, mode INTEGER NOT NULL,
 size INTEGER NOT NULL, mtime INTEGER NOT NULL, ctime INTEGER NOT NULL, ino INTEGER NOT NULL, dev INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS live_version (
 op INTEGER NOT NULL REFERENCES live_op, path BLOB NOT NULL,
 old_hash TEXT REFERENCES live_blob, new_hash TEXT REFERENCES live_blob,
 old_mode INTEGER, new_mode INTEGER, PRIMARY KEY(op,path)
);
CREATE INDEX IF NOT EXISTS live_version_by_path ON live_version(path,op);
CREATE TABLE IF NOT EXISTS live_turn (
 provider TEXT NOT NULL, session TEXT NOT NULL, turn TEXT NOT NULL, prompt TEXT NOT NULL,
 PRIMARY KEY(provider,session,turn)
);
CREATE TABLE IF NOT EXISTS live_call (
 id INTEGER PRIMARY KEY, provider TEXT NOT NULL, session TEXT NOT NULL, native_id TEXT NOT NULL,
 turn TEXT, agent TEXT, tool TEXT NOT NULL, transcript TEXT, state TEXT NOT NULL,
 start_seq INTEGER, end_seq INTEGER, UNIQUE(provider,session,native_id)
);
CREATE INDEX IF NOT EXISTS live_call_state ON live_call(state);
CREATE TABLE IF NOT EXISTS live_candidate (
 op INTEGER NOT NULL REFERENCES live_op, caller INTEGER NOT NULL REFERENCES live_call,
 PRIMARY KEY(op,caller)
);
CREATE TABLE IF NOT EXISTS live_evidence (
 op INTEGER NOT NULL, path BLOB NOT NULL, caller INTEGER NOT NULL REFERENCES live_call,
 reason TEXT NOT NULL, PRIMARY KEY(op,path,caller), FOREIGN KEY(op,path) REFERENCES live_version(op,path)
);
