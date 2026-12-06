-- Drop unused index on tracks.last_used_at to unlock Postgres HOT updates on touch_track().
DROP INDEX IF EXISTS idx_tracks_last_used;
ALTER TABLE tracks SET (fillfactor = 90);

-- Avoid full sequential scans of listens during hourly MV refreshes.
CREATE INDEX IF NOT EXISTS idx_listens_created_at ON listens (created_at);

-- Speed up popular fallback in /recs without full-MV sort.
CREATE INDEX IF NOT EXISTS idx_mv_rec_item_stats_popular
    ON mv_rec_item_stats (listeners DESC, title_key, performer_key);

-- Avoid full sequential scan of selections on /stop (clear_user_selections).
CREATE INDEX IF NOT EXISTS idx_selections_user_id ON selections (user_id);

-- Index-ordered reads for /fav and /albums pagination.
CREATE INDEX IF NOT EXISTS idx_favorites_user_added
    ON favorites (user_id, added_at DESC) INCLUDE (track_key, title, performer);
CREATE INDEX IF NOT EXISTS idx_saved_albums_user_added
    ON saved_albums (user_id, added_at DESC, album_key ASC);
