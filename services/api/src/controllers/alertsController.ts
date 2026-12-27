import type { FastifyRequest, FastifyReply } from 'fastify';
import { getRedis } from '../lib/redis';

interface AlertEntity {
  route_id: string | null;
  stop_id: string | null;
  direction_id: number | null;
}
interface ActiveAlert {
  alert_id: string;
  cause: number | null;
  effect: number | null;
  severity: number | null;
  header: string | null;
  active_from: number | null;
  active_until: number | null;
  entities: AlertEntity[];
}

const EFFECT_LABEL: Record<number, string> = {
  1: 'NO_SERVICE',
  2: 'REDUCED_SERVICE',
  3: 'SIGNIFICANT_DELAYS',
  4: 'DETOUR',
  5: 'ADDITIONAL_SERVICE',
  6: 'MODIFIED_SERVICE',
  7: 'OTHER_EFFECT',
  8: 'UNKNOWN_EFFECT',
  9: 'STOP_MOVED',
  10: 'NO_EFFECT',
  11: 'ACCESSIBILITY_ISSUE',
};
const CAUSE_LABEL: Record<number, string> = {
  1: 'UNKNOWN_CAUSE',
  2: 'OTHER_CAUSE',
  3: 'TECHNICAL_PROBLEM',
  4: 'STRIKE',
  5: 'DEMONSTRATION',
  6: 'ACCIDENT',
  7: 'HOLIDAY',
  8: 'WEATHER',
  9: 'MAINTENANCE',
  10: 'CONSTRUCTION',
  11: 'POLICE_ACTIVITY',
  12: 'MEDICAL_EMERGENCY',
};

const rkey = (s: string | null | undefined) =>
  String(s || '')
    .toUpperCase()
    .replace(/[^A-Z0-9]/g, '');

export const handleLiveAlerts = async (req: FastifyRequest, reply: FastifyReply) => {
  try {
    const body = req.body as
      | { routes?: string[]; stops?: string[]; trips?: string[]; from?: number; to?: number }
      | undefined;
    const routes = new Set((body?.routes ?? []).map(rkey).filter(Boolean));
    const stops = new Set((body?.stops ?? []).map(String).filter(Boolean));
    const tFrom = body?.from ?? 0;
    const tTo = body?.to ?? 0;
    const noFilter = !routes.size && !stops.size;

    const raw = await getRedis().get('alerts:active');
    if (!raw) return reply.send({ alerts: [], matched: 0, total: 0 });

    let all: ActiveAlert[];
    try {
      const parsed = JSON.parse(raw);
      all = Array.isArray(parsed) ? parsed : (parsed.alerts ?? []);
    } catch {
      req.log.error('[LiveAlerts] bad JSON in alerts:active');
      return reply.send({ alerts: [], matched: 0, total: 0 });
    }

    const matched: any[] = [];
    for (const a of all) {
      if (tFrom && tTo) {
        const s = a.active_from ?? 0,
          e = a.active_until ?? 0;
        if (!((s === 0 || s <= tTo) && (e === 0 || e >= tFrom))) continue;
      }
      const hitRoutes = new Set<string>(),
        hitStops = new Set<string>(),
        ents: any[] = [];
      for (const ent of a.entities ?? []) {
        const rid = rkey(ent.route_id),
          sid = ent.stop_id ? String(ent.stop_id) : '';
        if (!noFilter) {
          const rOk = rid && routes.has(rid),
            sOk = sid && stops.has(sid);
          const ok =
            rid && sid ? Boolean(rOk && sOk) : rid ? Boolean(rOk) : sid ? Boolean(sOk) : false;
          if (!ok) continue;
        }
        ents.push({ route_id: ent.route_id ?? '', stop_id: ent.stop_id ?? '', trip_id: '' });
        if (rid) hitRoutes.add(rid);
        if (sid) hitStops.add(sid);
      }
      if (!ents.length) continue;
      matched.push({
        id: a.alert_id,
        header: a.header ?? '',
        description: '',
        url: '',
        effect: EFFECT_LABEL[a.effect ?? 8] ?? 'UNKNOWN_EFFECT',
        cause: CAUSE_LABEL[a.cause ?? 1] ?? 'UNKNOWN_CAUSE',
        severity: a.severity,
        routes: [...hitRoutes],
        stops: [...hitStops],
        trips: [],
        entities: ents,
        start: a.active_from ?? 0,
        end: a.active_until ?? 0,
      });
    }

    const ORDER: Record<string, number> = {
      NO_SERVICE: 0,
      DETOUR: 1,
      REDUCED_SERVICE: 1,
      SIGNIFICANT_DELAYS: 1,
      MODIFIED_SERVICE: 2,
      STOP_MOVED: 2,
    };
    matched.sort((x, y) => (ORDER[x.effect] ?? 3) - (ORDER[y.effect] ?? 3));

    return reply.send({ alerts: matched, matched: matched.length, total: all.length });
  } catch (err) {
    req.log.error(err, '[LiveAlerts] failed');
    return reply.status(500).send({ error: 'LIVE_ALERTS_ERROR' });
  }
};
