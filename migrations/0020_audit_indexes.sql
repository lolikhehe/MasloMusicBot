-- Cover reverse co-occurrence lookups (b -> a) in recommendations().
CREATE INDEX IF NOT EXISTS idx_mv_rec_cooccurrence_b
    ON mv_rec_cooccurrence (b_t, b_p) INCLUDE (a_t, a_p, score);
