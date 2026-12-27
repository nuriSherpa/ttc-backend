import { readFile } from 'node:fs/promises';
import { z } from 'zod';
import { findGtfsResource, type GtfsResource } from './ckan.js';
import type { Logger } from './logger.js';

const ResolverSchema = z.discriminatedUnion('type', [
  z.object({
    type: z.literal('ckan'),
    baseUrl: z.string().url(),
    package: z.string(),
    resourceName: z.string().optional(),
  }),
  z.object({ type: z.literal('url'), url: z.string().url() }),
]);

// Realtime feed schema. The `secretEnv` field is the name of an environment variable that holds the API key (the key itself never goes in this file).
const RtFeedSchema = z.object({
  url: z.string().url(),
  pollSeconds: z.number().int().positive().optional(),
});

const RealtimeSchema = z.object({
  vehicles: RtFeedSchema.optional(),
  trip_updates: RtFeedSchema.optional(),
  alerts: RtFeedSchema.optional(),
  /** Name of the env var holding the API key (the key itself never goes in this file). */
  secretEnv: z
    .string()
    .regex(/^[A-Z][A-Z0-9_]*$/)
    .optional(),
  authQueryParam: z.string().default('key'),
});

const FeedSourceSchema = z
  .object({
    // matches ops.agency_source_check: ^[a-z][a-z0-9_]*$
    id: z.string().regex(/^[a-z][a-z0-9_]*$/, 'id must match [a-z][a-z0-9_]*'),
    name: z.string().optional(),
    timezone: z.string().default('America/Toronto'),
    /** Optional. If present it must equal "<id>:" (ops.agency_prefix_chk). */
    idPrefix: z.string().optional(),
    hasRealtime: z.boolean().optional(),
    bbox: z.tuple([z.number(), z.number(), z.number(), z.number()]).optional(),
    enabled: z.boolean().default(true),
    activateDaysBeforeStart: z.coerce.number().int().nonnegative().optional(),
    resolver: ResolverSchema.optional(),
    url: z.string().url().optional(),
    realtime: RealtimeSchema.optional(),
  })
  .superRefine((s, ctx) => {
    if (!s.resolver && !s.url) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        message: 'source needs either `resolver` or `url`',
      });
    }
    if (s.idPrefix !== undefined && s.idPrefix !== `${s.id}:`) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        message: `idPrefix must be "${s.id}:" (or omitted)`,
        path: ['idPrefix'],
      });
    }
  })
  .transform((s) => ({
    ...s,
    resolver: s.resolver ?? { type: 'url' as const, url: s.url! },
    idPrefix: `${s.id}:`,
    hasRealtime: s.hasRealtime ?? s.realtime !== undefined,
  }));

export type FeedSource = Omit<z.infer<typeof FeedSourceSchema>, 'url'>;

export async function loadSources(path: string): Promise<FeedSource[]> {
  const sources = z
    .array(FeedSourceSchema)
    .min(1)
    .parse(JSON.parse(await readFile(path, 'utf8')));

  if (new Set(sources.map((s) => s.id)).size !== sources.length) {
    throw new Error('duplicate source id in feeds file');
  }
  return sources as FeedSource[];
}

export async function resolveResource(src: FeedSource, log: Logger): Promise<GtfsResource | null> {
  const r = src.resolver;
  if (r.type === 'ckan') {
    return findGtfsResource(r.package, r.resourceName, log, r.baseUrl);
  }
  let lm = '';
  let size = 0;
  try {
    const res = await fetch(r.url, {
      method: 'HEAD',
      headers: { 'User-Agent': 'transit-maintainer/0.1' },
    });
    if (res.ok) {
      lm = res.headers.get('last-modified') ?? res.headers.get('etag') ?? '';
      size = Number(res.headers.get('content-length') ?? 0);
    }
  } catch {
    /* fall through */
  }
  log.debug({ url: r.url, lm }, 'resolved direct url');
  return { name: src.id, url: r.url, last_modified: lm, size };
}
