-- The predicate is always true (items.sequence is CHECKed positive), so every item
-- is indexed. It is there to hide this index from ordinary project reads: SQLite uses
-- a partial index only for queries that state its predicate, and only the sync scan does.
CREATE INDEX idx_items_sync_scan ON items (project_id, requester, sequence)
WHERE sequence > 0;
