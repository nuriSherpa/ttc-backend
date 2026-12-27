import { readFile } from 'node:fs/promises';
import { z } from 'zod';

const ResolverSchema = z.discriminatedUnion('type', [
  z.object({
    type: z.literal('direct'),
    url: z.string().url(),
    checksum_url: z.string().url().optional(),
    checksum_algo: z.enum(['md5', 'sha256']).default('md5'),
  }),
  z.object({
    type: z.literal('html_links'),
    page_url: z.string().url(),
    link_pattern: z.string(),
    pick: z.enum(['first', 'last']).default('first'),
  }),
  z.object({
    type: z.literal('arcgis_layer'),
    layer_url: z.string().url(),
    where: z.string().default('1=1'),
    out_fields: z.string().default('*'),
    oid_field: z.string().optional(),
    edit_field: z.string().optional(),
    geometry: z.boolean().default(true),
    page_size: z.number().int().min(10).max(5000).default(1000),
    page_delay_ms: z.number().int().min(0).default(150),
    refresh_days: z.number().positive().default(30),
    est_bytes_per_feature: z.number().positive().default(2000),
  }),
  z.object({
    type: z.literal('ckan'),
    base_url: z.string().url(),
    package: z.string(),
    prefer_format: z.string().default('csv'),
    name_contains: z.string().optional(),
  }),
]);

const ValidateSchema = z.object({
  type: z.enum(['pbf', 'zip', 'any']).default('any'),
  min_bytes: z.number().int().nonnegative().default(1),
});

const DatasetSchema = z.object({
  id: z.string().regex(/^[a-z][a-z0-9_]*$/, 'id must match [a-z][a-z0-9_]*'),
  enabled: z.boolean().default(true),
  purpose: z.string().optional(),
  check_interval_hours: z.number().positive().default(24),
  keep_versions: z.number().int().min(1).default(2),
  resolver: ResolverSchema,
  validate: ValidateSchema.default({}),
});

export type MapDataset = z.infer<typeof DatasetSchema>;
export type MapResolver = MapDataset['resolver'];

const FileSchema = z.object({
  region: z.string().optional(),
  datasets: z.array(DatasetSchema).min(1),
});

export async function loadMapDatasets(path: string): Promise<MapDataset[]> {
  const { datasets } = FileSchema.parse(JSON.parse(await readFile(path, 'utf8')));
  if (new Set(datasets.map((d) => d.id)).size !== datasets.length) {
    throw new Error('duplicate dataset id in map datasets file');
  }
  return datasets;
}
