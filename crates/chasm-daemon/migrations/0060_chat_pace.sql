-- What `chasmd` measured of how each session's agent worked (its turns, model
-- calls and their times), with how far its runs are read, as JSON. A session
-- is measured from its first run when it is next opened.
CREATE TABLE chat_pace (
    session_id TEXT PRIMARY KEY,
    state      TEXT NOT NULL
) WITHOUT ROWID;
