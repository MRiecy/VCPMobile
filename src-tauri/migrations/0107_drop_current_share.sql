-- Share handoff is one-shot in-memory injection; remove legacy SQLite share draft persistence.
DROP TABLE IF EXISTS current_share;
