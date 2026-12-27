import type { Redis } from 'ioredis';

/** Key families the ingester writes. Every one is written with a TTL. */
const PATTERNS = [
  'veh:*',
  'arr:*',
  'seg:*',
  'geo:vehicles',
  'geo:vehicles:tmp',
  'alerts:active',
  'meta:live',
];
const MIN_INTERVAL_MS = 5 * 60_000;
let lastRun = 0;

export interface RedisSweepStats {
  scanned: number;
  removed: number; // keys that had no expiry
  ms: number;
}

/**
 * Safety net, not the main cleanup: live keys expire on their own TTL. This removes keys that
 * have NO expiry (left by an older version or a partial write). Throttled; returns null when
 * skipped. SCAN is incremental, so it does not block Redis. Assumes no ioredis keyPrefix.
 */
export async function sweepRedis(redis: Redis): Promise<RedisSweepStats | null> {
  const t0 = Date.now();
  if (t0 - lastRun < MIN_INTERVAL_MS) return null;
  let scanned = 0;
  let removed = 0;

  for (const pattern of PATTERNS) {
    let cursor = '0';
    do {
      const [next, keys] = await redis.scan(cursor, 'MATCH', pattern, 'COUNT', 1000);
      cursor = next;
      if (keys.length === 0) continue;
      scanned += keys.length;
      const p = redis.pipeline();
      for (const k of keys) p.ttl(k);
      const res = (await p.exec()) ?? [];
      const dead = keys.filter((_, i) => res[i]?.[1] === -1); // -1 = no expiry, -2 = gone
      if (dead.length > 0) removed += await redis.unlink(...dead);
    } while (cursor !== '0');
  }

  lastRun = t0;
  return { scanned, removed, ms: Date.now() - t0 };
}
