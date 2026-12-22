CREATE TABLE IF NOT EXISTS plans(id TEXT, rev INTEGER, body TEXT, PRIMARY KEY(id,rev));
CREATE TABLE IF NOT EXISTS progress(plan TEXT,node TEXT,status TEXT,message TEXT,PRIMARY KEY(plan,node));
CREATE TABLE IF NOT EXISTS runs(workspace TEXT,plan TEXT,node TEXT,run TEXT,job TEXT,PRIMARY KEY(workspace,plan,node,run));
CREATE TABLE IF NOT EXISTS evidence(
    id INTEGER PRIMARY KEY, workspace TEXT, plan TEXT, node TEXT,
    name TEXT, digest TEXT, content BLOB,
    UNIQUE(workspace,plan,node,name,digest));
CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY,ts REAL,plan TEXT,node TEXT,kind TEXT,message TEXT);
