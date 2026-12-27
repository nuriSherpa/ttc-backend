import { setTimeout as sleep } from 'node:timers/promises';
import type { Logger } from '../logger.js';

export interface FetchOptions {
  timeoutMs: number;
  retries: number;
  logger: Logger;
  /** Safe-to-log form of the URL (no key). */
  label: string;
  /** If set, scrubbed from error messages. */
  secret?: string | null;
}

export async function fetchFeed(url: string, opts: FetchOptions): Promise<Uint8Array> {
  const scrub = (s: string) => (opts.secret ? s.split(opts.secret).join('***') : s);
  let lastError = '';

  for (let attempt = 0; attempt <= opts.retries; attempt++) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), opts.timeoutMs);
    const started = Date.now();
    try {
      const res = await fetch(url, {
        method: 'GET',
        headers: {
          Accept: 'application/x-protobuf, application/octet-stream, */*',
          'Accept-Encoding': 'gzip',
          'User-Agent': 'rt-ingestor/0.1',
        },
        signal: controller.signal,
      });
      clearTimeout(timer);
      if (!res.ok) throw new Error(`HTTP ${res.status} ${res.statusText}`);
      const buffer = new Uint8Array(await res.arrayBuffer());
      opts.logger.debug(
        { url: opts.label, bytes: buffer.byteLength, ms: Date.now() - started, attempt },
        'feed fetched',
      );
      return buffer;
    } catch (err) {
      clearTimeout(timer);
      lastError = scrub((err as Error).message);
      opts.logger.warn({ url: opts.label, attempt, err: lastError }, 'feed fetch failed');
      if (attempt < opts.retries) await sleep(500 * Math.pow(2, attempt));
    }
  }
  throw new Error(`fetch failed after ${opts.retries + 1} attempts: ${lastError}`);
}
