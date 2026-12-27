import { spawn } from 'node:child_process';
import type { Logger } from './logger.js';

export interface RunLoaderOptions {
  skipActivate?: boolean;
}

/**
 * Run /tools/load_gtfs.sh <source> <gtfs_dir> <feed_version>.
 *
 * The script must, in this order:
 *   1. INSERT INTO ops.feed_version (source, feed_version, ...) ON CONFLICT ...
 *   2. Load core.* rows tagged with feed_version
 *   3. SELECT ops.detect_units(feed_version)
 *   4. If $SKIP_ACTIVATE != '1':
 *        SELECT ops.activate_feed(source, feed_version, 14)
 *
 * The maintainer does NOT set SKIP_ACTIVATE — each source flips its own
 * ops.feed pointer before the snapshot/walk phase.
 */
export function runLoader(
  script: string,
  source: string,
  gtfsDir: string,
  feedVersion: string,
  log: Logger,
  opts: RunLoaderOptions = {},
): Promise<void> {
  log.info(
    { script, source, gtfsDir, feedVersion, skipActivate: !!opts.skipActivate },
    'running gtfs loader',
  );

  return new Promise<void>((resolve, reject) => {
    const env = { ...process.env };
    if (opts.skipActivate) env.SKIP_ACTIVATE = '1';

    const child = spawn('bash', [script, source, gtfsDir, feedVersion], {
      stdio: 'inherit',
      env,
    });
    child.on('error', (err) => {
      log.error({ err: err.message }, 'loader failed to start');
      reject(err);
    });
    child.on('close', (code) => {
      if (code === 0) {
        log.info({ source, feedVersion }, 'loader succeeded');
        resolve();
      } else {
        log.error({ code, source, feedVersion }, 'loader failed');
        reject(new Error(`loader exited with code ${code}`));
      }
    });
  });
}
