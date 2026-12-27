import Redis from 'ioredis';

let redis: Redis | null = null;

export function getRedis(): Redis {
  if (!redis) {
    const redisUrl = process.env.REDIS_URL;

    const options = {
      host: process.env.REDIS_HOST || 'projectt-redis',
      port: Number(process.env.REDIS_PORT || 6379),
      password: process.env.REDIS_PASSWORD || undefined,
      db: Number(process.env.REDIS_DB || 0),
      connectTimeout: Number(process.env.REDIS_CONNECT_TIMEOUT || 10000),
      maxRetriesPerRequest: Number(process.env.REDIS_MAX_RETRIES || 3),
      lazyConnect: process.env.REDIS_LAZY_CONNECT === 'true',
    };

    redis = redisUrl
      ? new Redis(redisUrl, {
          db: options.db,
          connectTimeout: options.connectTimeout,
          maxRetriesPerRequest: options.maxRetriesPerRequest,
          lazyConnect: options.lazyConnect,
        })
      : new Redis(options);

    redis.on('connect', () => {
      console.log('[Redis] Connected to TTC Redis');
    });

    redis.on('ready', () => {
      console.log('[Redis] Ready to receive commands');
    });

    redis.on('error', (err) => {
      console.error('[Redis] Connection error:', err.message);
    });
  }

  return redis;
}
