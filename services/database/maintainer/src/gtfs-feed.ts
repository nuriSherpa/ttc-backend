import { createHash } from 'node:crypto';
import { createReadStream, createWriteStream } from 'node:fs';
import { mkdir, readFile, rename, rm } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';
import AdmZip from 'adm-zip';
import { parse as parseSync } from 'csv-parse/sync';
import type { Logger } from './logger.js';

export interface FeedInfo {
  feed_version: string;
  start_date: string; // YYYY-MM-DD
  end_date: string; // YYYY-MM-DD
}

type Rec = Record<string, string>;

const norm = (h: string) => h.trim().toLowerCase();
const compact = (d: string) => d.replace(/-/g, '');
const fmt = (d: string) => `${d.slice(0, 4)}-${d.slice(4, 6)}-${d.slice(6, 8)}`;

/**
 * Read feed_info.txt if present, else hash the zip for the version and
 * derive the validity window from calendar.txt / calendar_dates.txt.
 */
export async function readFeedInfoLoose(dir: string, zipPath: string): Promise<FeedInfo> {
  const opts = {
    bom: true,
    columns: (h: string[]) => h.map(norm),
    skip_empty_lines: true,
    trim: true,
  };

  let version = '',
    start = '',
    end = '';

  try {
    const row = (parseSync(await readFile(join(dir, 'feed_info.txt'), 'utf8'), opts) as Rec[])[0];

    version = row?.feed_version ?? '';
    start = /^\d{8}$/.test(row?.feed_start_date ?? '') ? row!.feed_start_date! : '';
    end = /^\d{8}$/.test(row?.feed_end_date ?? '') ? row!.feed_end_date! : '';
  } catch {
    /* no feed_info.txt */
  }

  if (!version) {
    const h = createHash('sha256');
    for await (const c of createReadStream(zipPath)) {
      h.update(c as Buffer);
    }
    version = 'z' + h.digest('hex').slice(0, 12);
  }

  if (!start || !end) {
    let lo = '99999999',
      hi = '00000000';

    for (const [f, cols] of [
      ['calendar', ['start_date', 'end_date']],
      ['calendar_dates', ['date']],
    ] as const) {
      try {
        for (const r of parseSync(await readFile(join(dir, `${f}.txt`), 'utf8'), opts) as Rec[]) {
          for (const c of cols) {
            const v = r[c] ?? '';
            if (/^\d{8}$/.test(v)) {
              if (v < lo) lo = v;
              if (v > hi) hi = v;
            }
          }
        }
      } catch {
        /* file absent */
      }
    }

    if (hi < lo) throw new Error('cannot determine feed validity dates');

    start = start || lo;
    end = end || hi;
  }

  return {
    feed_version: version,
    start_date: fmt(start),
    end_date: fmt(end),
  };
}

/** Stream a URL to `dest` (via a .part file, renamed on success). */
export async function downloadZip(url: string, dest: string, log: Logger): Promise<void> {
  await mkdir(dirname(dest), { recursive: true });

  const tmp = `${dest}.part`;
  const started = Date.now();

  const res = await fetch(url, {
    headers: { 'User-Agent': 'transit-maintainer/0.1' },
    redirect: 'follow',
  });

  if (!res.ok || !res.body) {
    throw new Error(`download failed: HTTP ${res.status} for ${url}`);
  }

  try {
    await pipeline(Readable.fromWeb(res.body as never), createWriteStream(tmp));

    await rename(tmp, dest);
  } catch (err) {
    await rm(tmp, { force: true });
    throw err;
  }

  log.info({ url, ms: Date.now() - started }, 'downloaded zip');
}

/** Extract a GTFS zip into `dir`, replacing any previous contents. */
export async function extractZip(zipPath: string, dir: string, log: Logger): Promise<void> {
  await rm(dir, { recursive: true, force: true });
  await mkdir(dir, { recursive: true });

  const zip = new AdmZip(zipPath);
  const entries = zip.getEntries().filter((e) => !e.isDirectory);

  for (const e of entries) {
    // Flatten any folder inside the zip; GTFS files must sit at the top level.
    const name = e.entryName.split('/').pop()!;

    if (!name.endsWith('.txt')) continue;

    zip.extractEntryTo(e, dir, false, true, false, name);
  }

  log.info({ files: entries.length, dir }, 'extracted zip');
}
