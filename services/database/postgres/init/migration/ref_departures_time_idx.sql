-- Speeds up the "next 60 minutes" window scan in redis.ts.
-- Run on its own, outside any transaction (not through a migration wrapped in BEGIN/COMMIT).
CREATE INDEX CONCURRENTLY IF NOT EXISTS dep_boardable_time_idx
  ON ref.departures (departs_at) WHERE boardable;
ANALYZE ref.departures;
