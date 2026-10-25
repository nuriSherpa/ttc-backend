import { spawn } from 'node:child_process';
import type { Logger } from './logger.js';

export interface RunLoaderOptions {
  skipActivate?: boolean;
}

/**
 * Run /tools/load_gtfs.sh <gtfs_dir> <feed_version> as a child process,
 * streaming its output to our stdout. Inherits env (PG*, DATABASE_URL).
 *
 * If `skipActivate` is true, sets SKIP_ACTIVATE=1 so load_gtfs.sh loads
 * core.* + ops.units only — no ref.rebuild, no ops.feed flip. The caller
 * must invoke ops.activate_feed() explicitly after walk compute finishes.
 */
export function runLoader(
  script: string,
  gtfsDir: string,
  feedVersion: string,
  log: Logger,
  opts: RunLoaderOptions = {},
): Promise<void> {
  log.info(
    { script, gtfsDir, feedVersion, skipActivate: !!opts.skipActivate },
    'running gtfs loader',
  );

  return new Promise<void>((resolve, reject) => {
    const env = { ...process.env };
    if (opts.skipActivate) env.SKIP_ACTIVATE = '1';

    const child = spawn('bash', [script, gtfsDir, feedVersion], {
      stdio: 'inherit',
      env,
    });

    child.on('error', (err) => {
      log.error({ err: err.message }, 'loader failed to start');
      reject(err);
    });

    child.on('close', (code) => {
      if (code === 0) {
        log.info({ feedVersion }, 'loader succeeded');
        resolve();
      } else {
        const e = new Error(`loader exited with code ${code}`);
        log.error({ code, feedVersion }, 'loader failed');
        reject(e);
      }
    });
  });
}
