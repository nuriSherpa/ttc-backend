// Turns one decoded GTFS-RT alert into (a) the columns stored on rt.alert and
// (b) a list of routing impacts stored in rt.alert_impact. Pure: no I/O.
import type { ParsedAlert } from '../decode/types.js';
import { cleanText, extendThroughNightlyWindow, nightlyWindow, parseDelaySeconds } from './text.js';

export const PARSER_VERSION = 'alerts-v2';

/** Open-ended alerts older than this are treated as possibly forgotten by the agency. */
const STALE_OPEN_MS = 120 * 86_400_000;
/** Safety cap on impacts per alert (one impact per route). */
const MAX_ROUTES = 500;

export type ImpactType =
  | 'stop_closed' | 'stop_moved' | 'segment_closed' | 'route_suspended' | 'detour'
  | 'route_change' | 'facility_out' | 'delay' | 'schedule_change' | 'info';
export type RoutingAction = 'block' | 'reroute' | 'avoid' | 'warn' | 'none';
export type Scope = 'route' | 'stop' | 'station' | 'segment' | 'network';
export type StopRole =
  | 'affected' | 'closed' | 'skipped' | 'replacement' | 'segment_from' | 'segment_to'
  | 'leave' | 'rejoin' | 'facility';
export type Resolution = 'feed_entity' | 'stop_code' | 'name' | 'unresolved';

export interface ImpactStop {
  stop_id: string | null; role: StopRole; seq: number; resolution: Resolution;
  confidence: number; raw_text: string | null;
}

export interface Impact {
  impact_key: string; impact_type: ImpactType; routing_action: RoutingAction;
  accessibility_only: boolean; scope: Scope;
  route_id: string | null; route_key: string | null;
  direction: 'N' | 'S' | 'E' | 'W' | null;
  facility_type: 'elevator' | 'escalator' | null;
  delay_s: number | null;
  valid_from: Date | null; valid_to: Date | null; end_is_real: boolean; daily_window: string | null;
  effect_raw: number | null;
  parse_status: 'structured' | 'parsed' | 'partial' | 'unparsed';
  confidence: number; text_en: string | null; source_url: string | null;
  detail: Record<string, unknown>; stops: ImpactStop[];
}

export interface NormalizedAlert {
  raw: ParsedAlert; header: string | null; description: string | null; kind: string;
  facility: 'elevator' | 'elevator_partial' | 'escalator' | null;
  needs_reroute: boolean; daily_window: string | null;
  active_from: Date | null; active_until: Date | null; impacts: Impact[];
}

// ── classification regexes ───────────────────────────────────────────
const EQUIP_RE = /\b(?:elevators?|lifts?|escalators?)\b/i;
const ELEVATOR_RE = /\b(?:elevators?|lifts?)\b/i;
const ESCALATOR_RE = /\bescalators?\b/i;
const OUTAGE_RE =
  /out of service|out-of-service|closure|closed|unavailable|not available|no (?:elevator|escalator) access|under repair|repairs?\b/i;
const PARTIAL_RE = /can (?:still )?access|alternat|instead|other elevator/i;
const REROUTE_RE = /\bdetour|re-?rout|route change|route modified|diverted/i;
const WINDOW_RE = /between\s+(\d{1,2}:\d{2})\s+and\s+(\d{1,2}:\d{2})/i;
const CLOSED_RE = /\bclos(?:ed|ure)\b|not (?:in service|served|be serviced)|out of service/i;
const NOT_SERVED_RE = /stops? not served|not (?:be )?serv(?:ed|iced)|will not serve|skipped/i;

/** TTC files rider-survey prompts as NO_EFFECT alerts; they are not service information. */
export const keepAlert = (r: ParsedAlert) =>
  !(r.effect === 10 && /tell us about|survey|feedback/i.test(r.header_text ?? ''));

function kindOf(effect: number | null): string {
  switch (effect) {
    case 1: case 2: return 'disruption';
    case 3: return 'delay';
    case 4: case 9: return 'detour';
    case 5: case 6: return 'service_change';
    case 11: return 'facility_outage';
    default: return 'info';
  }
}

/** Ids in the DB are agency-prefixed ("ttc:1"); leave already-prefixed ids alone. */
const pfx = (source: string, id: string) => (id.includes(':') ? id : `${source}:${id}`);

/** GO route ids carry a static-feed release prefix ("11260127-LW"); the stable key is "go:LW". */
export function routeKeyOf(source: string, routeId: string): string {
  const bare = routeId.includes(':') ? routeId.slice(routeId.indexOf(':') + 1) : routeId;
  return source === 'go' ? `go:${bare.replace(/^\d{6,8}-/, '')}` : `${source}:${bare}`;
}

function cleanEnd(source: string, d: Date | null): Date | null {
  if (!d) return null;
  if (source === 'go') return null; // synthetic, moves between polls
  if (d.getUTCFullYear() >= 2100) return null; // MiWay "no end" = year 3000
  return d;
}

function endIsReal(source: string, end: Date | null, now: Date): boolean {
  if (!end || source === 'go') return false;
  if (end.getUTCFullYear() >= 2100) return false;
  if (end.getTime() - now.getTime() > 365 * 86_400_000) return false;
  const y = end.getUTCFullYear(), m = end.getUTCMonth(), d = end.getUTCDate();
  if ((y === 2027 && m === 11 && d >= 30) || (y === 2028 && m === 0 && d === 1)) return false; // filler
  return true;
}

function directionOf(text: string): Impact['direction'] {
  const found = new Set<string>();
  for (const m of text.matchAll(/\b(north|south|east|west)bound\b/gi)) found.add(m[1]![0]!.toUpperCase());
  return found.size === 1 ? ([...found][0] as Impact['direction']) : null;
}

/** "Stops 1234, 5678 and 9012 will not be serviced" -> codes. Collects every occurrence (YRT style). */
function skippedStopCodes(text: string): string[] {
  const out = new Set<string>();
  const re =
    /\bstops?\s+((?:#?\d{3,5}\s*(?:,|and|&)?\s*)+?)\s*(?:will\s+)?(?:not\s+(?:be\s+)?serv|be\s+skipped|closed)/gi;
  for (const m of text.matchAll(re)) for (const c of m[1]!.matchAll(/\d{3,5}/g)) out.add(c[0]);
  return [...out];
}

/** Stop numbers listed under an "Alternate stops" heading (YRT style). */
function alternateStopCodes(text: string): string[] {
  const i = text.search(/alternate stops?/i);
  if (i < 0) return [];
  const out = new Set<string>();
  for (const m of text.slice(i).matchAll(/\bstop\s+#?(\d{3,5})\b/gi)) out.add(m[1]!);
  return [...out];
}

function replacementCode(text: string): string | null {
  const m = /(?:use|relocated to|moved to|boarding at)\s+stop\s+#?(\d{3,5})/i.exec(text);
  return m ? m[1]! : null;
}

export function normalizeAlert(source: string, r: ParsedAlert, now: Date = new Date()): NormalizedAlert {
  const header = cleanText(r.header_text);
  const description = cleanText(r.description_text);
  const head = header ?? '';
  const text = `${head} ${description ?? ''}`;
  const lower = text.toLowerCase();

  // ── facility / reroute classification ──────────────────────────────
  const probe = EQUIP_RE.test(head) ? head : text;
  const facilityOutage = r.effect === 11 || (EQUIP_RE.test(head) && OUTAGE_RE.test(text));
  let facility: NormalizedAlert['facility'] = null;
  if (facilityOutage) {
    if (ELEVATOR_RE.test(probe)) facility = PARTIAL_RE.test(text) ? 'elevator_partial' : 'elevator';
    else if (ESCALATOR_RE.test(probe)) facility = 'escalator';
  }
  const needs_reroute =
    !facilityOutage && (r.effect === 4 || REROUTE_RE.test(text) || (r.effect === 6 && /\bvia\b/i.test(text)));
  const w = facilityOutage ? WINDOW_RE.exec(text) : null;
  const daily_window = w ? `${w[1]}-${w[2]}` : nightlyWindow(lower);

  // ── time ────────────────────────────────────────────────────────────
  const starts = r.active_periods.map((p) => p.start_at).filter((d): d is Date => !!d);
  const ends = r.active_periods.map((p) => p.end_at).filter((d): d is Date => !!d);
  const rawStart = starts.sort((a, b) => a.getTime() - b.getTime())[0] ?? null;
  const rawEnd0 = ends.sort((a, b) => b.getTime() - a.getTime())[0] ?? null;
  const rawEnd = rawEnd0 ? extendThroughNightlyWindow(rawEnd0, daily_window) : null;
  const real = endIsReal(source, rawEnd, now);
  const open = rawEnd === null;
  const staleOpen = open && rawStart !== null && now.getTime() - rawStart.getTime() > STALE_OPEN_MS;
  // May the router act hard (block/reroute) on this alert? Needs a trustworthy end, or an
  // open-ended alert that is still fresh. GO's synthetic ends and MiWay's filler never qualify.
  const inForce = (real || (open && source !== 'go')) && !staleOpen;

  const kind = facilityOutage ? 'facility_outage' : kindOf(r.effect);
  const base = {
    valid_from: rawStart,
    valid_to: real ? rawEnd : null,
    end_is_real: real,
    daily_window,
    effect_raw: r.effect,
    text_en: description ? `${head}\n${description}`.trim() : header,
    source_url: r.url,
  };

  // ── entities ────────────────────────────────────────────────────────
  const routeIds = [...new Set(r.informed_entities.map((e) => e.route_id).filter((x): x is string => !!x))].slice(0, MAX_ROUTES);
  const stopIds = [...new Set(r.informed_entities.map((e) => e.stop_id).filter((x): x is string => !!x))];
  const entityStops = (role: StopRole): ImpactStop[] =>
    stopIds.map((s, i) => ({ stop_id: pfx(source, s), role, seq: i, resolution: 'feed_entity', confidence: 1, raw_text: null }));
  const dir = directionOf(text);
  const hasRoutes = routeIds.length > 0;
  const hasStops = stopIds.length > 0;

  const impacts: Impact[] = [];
  const add = (
    i: Omit<Impact, 'impact_key' | 'valid_from' | 'valid_to' | 'end_is_real' | 'daily_window' | 'effect_raw'
      | 'text_en' | 'source_url' | 'detail'> & { detail?: Record<string, unknown>; key?: string },
  ) => {
    const { key, detail, ...rest } = i;
    impacts.push({
      ...base, ...rest,
      detail: { ...(staleOpen ? { stale_open: true } : {}), ...(detail ?? {}) },
      impact_key: key ?? [rest.impact_type, rest.route_key ?? '', rest.direction ?? ''].join('|'),
    });
  };
  const perRoute = (fn: (routeId: string | null, routeKey: string | null) => void) => {
    if (!hasRoutes) fn(null, null);
    else for (const id of routeIds) fn(pfx(source, id), routeKeyOf(source, id));
  };
  const scopeOf = (rid: string | null): Scope => (rid ? 'route' : 'network');

  if (facilityOutage) {
    // One impact per stop: an elevator out at station A must not constrain station B.
    const ftype: Impact['facility_type'] = facility === 'escalator' ? 'escalator' : facility ? 'elevator' : null;
    const action: RoutingAction = facility === 'elevator' ? 'avoid' : 'warn';
    const accessible = facility !== 'escalator';
    if (!hasStops) {
      add({ impact_type: 'facility_out', routing_action: 'warn', accessibility_only: accessible, scope: 'station',
        route_id: null, route_key: null, direction: null, facility_type: ftype, delay_s: null,
        parse_status: 'partial', confidence: 0.4, stops: [], key: 'facility_out|nostop' });
    }
    for (const [i, s] of stopIds.entries()) {
      add({ impact_type: 'facility_out', routing_action: action, accessibility_only: accessible, scope: 'stop',
        route_id: null, route_key: null, direction: null, facility_type: ftype, delay_s: null,
        parse_status: facility ? 'structured' : 'partial', confidence: facility ? 0.9 : 0.4,
        stops: [{ stop_id: pfx(source, s), role: 'facility', seq: 0, resolution: 'feed_entity', confidence: 1, raw_text: null }],
        detail: { partial: facility === 'elevator_partial' }, key: `facility_out|${pfx(source, s)}|${i}` });
    }
  } else if (r.effect === 3 || (source === 'go' && /earlier or later|delays?\b/i.test(head))) {
    const sched = /earlier or later/i.test(text);
    const secs = parseDelaySeconds(text);
    perRoute((rid, rk) => add({
      impact_type: sched ? 'schedule_change' : 'delay', routing_action: 'warn', accessibility_only: false,
      scope: scopeOf(rid), route_id: rid, route_key: rk, direction: dir, facility_type: null, delay_s: secs,
      parse_status: secs ? 'parsed' : 'structured', confidence: 0.6, stops: [] }));
  } else if (r.effect === 9 || (hasStops && CLOSED_RE.test(text) && source === 'miway')) {
    // MiWay files nearly everything as STOP_MOVED; text says whether the stop is closed or moved.
    const closed = CLOSED_RE.test(text);
    const repl = replacementCode(text);
    const act: RoutingAction = closed && inForce && real ? 'block' : 'warn';
    perRoute((rid, rk) => {
      const stops = entityStops(closed ? 'closed' : 'affected');
      if (repl) stops.push({ stop_id: `${source}:${repl}`, role: 'replacement', seq: 0, resolution: 'stop_code', confidence: 0.6, raw_text: repl });
      add({ impact_type: closed ? 'stop_closed' : 'stop_moved', routing_action: act, accessibility_only: false,
        scope: 'stop', route_id: rid, route_key: rk, direction: dir, facility_type: null, delay_s: null,
        parse_status: hasStops ? 'parsed' : 'partial', confidence: closed ? 0.7 : 0.5, stops,
        detail: { replacement_code: repl } });
    });
  } else if (r.effect === 1 && !hasStops && hasRoutes) {
    perRoute((rid, rk) => add({
      impact_type: 'route_suspended', routing_action: inForce ? 'block' : 'warn', accessibility_only: false,
      scope: 'route', route_id: rid, route_key: rk, direction: dir, facility_type: null, delay_s: null,
      parse_status: 'structured', confidence: 0.7, stops: [] }));
  } else if ((r.effect === 1 || r.effect === 2) && hasStops && !hasRoutes) {
    // Station/stop-only entities with no service: the stops themselves are closed.
    add({ impact_type: 'stop_closed', routing_action: inForce ? 'block' : 'warn', accessibility_only: false,
      scope: 'stop', route_id: null, route_key: null, direction: dir, facility_type: null, delay_s: null,
      parse_status: 'structured', confidence: 0.6, stops: entityStops('closed'), key: 'stop_closed||' + (dir ?? '') });
  } else if ((r.effect === 1 || r.effect === 2) && hasStops && hasRoutes) {
    // Route + stop entities with no service: a closed section on that route.
    perRoute((rid, rk) => add({
      impact_type: 'segment_closed', routing_action: inForce ? 'block' : 'warn', accessibility_only: false,
      scope: 'segment', route_id: rid, route_key: rk, direction: dir, facility_type: null, delay_s: null,
      parse_status: 'structured', confidence: 0.6, stops: entityStops('affected') }));
  } else if (hasStops && hasRoutes && (r.effect === 4 || (r.effect === 6 && NOT_SERVED_RE.test(text)))) {
    // A detour: the route keeps running but skips the listed stops (TTC lists them as entities).
    perRoute((rid, rk) => add({
      impact_type: 'detour', routing_action: inForce ? 'reroute' : 'warn', accessibility_only: false,
      scope: 'route', route_id: rid, route_key: rk, direction: dir, facility_type: null, delay_s: null,
      parse_status: 'structured', confidence: inForce ? 0.7 : 0.4, stops: entityStops('skipped'),
      detail: { needs_detour_service: true, skipped_from: 'feed_entity' } }));
  } else if (r.effect === 6) {
    // Long-running re-routing (TTC "Route change, due to ... construction"). Checked before the
    // generic reroute test, because those headlines contain the words "route change".
    perRoute((rid, rk) => add({
      impact_type: 'route_change', routing_action: 'warn', accessibility_only: false, scope: scopeOf(rid),
      route_id: rid, route_key: rk, direction: dir, facility_type: null, delay_s: null,
      parse_status: 'structured', confidence: 0.5, stops: [] }));
  } else if (needs_reroute) {
    const codes = source === 'yrt' ? skippedStopCodes(text) : [];
    const alts = source === 'yrt' ? alternateStopCodes(text).filter((c) => !codes.includes(c)) : [];
    const known = codes.length > 0 && inForce;
    perRoute((rid, rk) => add({
      impact_type: 'detour', routing_action: known ? 'reroute' : 'warn', accessibility_only: false,
      scope: scopeOf(rid), route_id: rid, route_key: rk, direction: dir, facility_type: null, delay_s: null,
      parse_status: codes.length ? 'partial' : 'unparsed', confidence: codes.length ? 0.6 : 0.3,
      stops: [
        ...codes.map((c, i): ImpactStop => ({ stop_id: `${source}:${c}`, role: 'skipped', seq: i, resolution: 'stop_code', confidence: 0.6, raw_text: c })),
        ...alts.map((c, i): ImpactStop => ({ stop_id: `${source}:${c}`, role: 'replacement', seq: i, resolution: 'stop_code', confidence: 0.5, raw_text: c })),
      ],
      detail: { needs_detour_service: true } }));
  } else if (r.effect === 2 && !hasStops) {
    perRoute((rid, rk) => add({
      impact_type: 'schedule_change', routing_action: 'warn', accessibility_only: false, scope: scopeOf(rid),
      route_id: rid, route_key: rk, direction: dir, facility_type: null, delay_s: null,
      parse_status: 'structured', confidence: 0.5, stops: [] }));
  } else {
    perRoute((rid, rk) => add({
      impact_type: 'info', routing_action: 'none', accessibility_only: false,
      scope: rid ? 'route' : hasStops ? 'stop' : 'network', route_id: rid, route_key: rk, direction: dir,
      facility_type: null, delay_s: null, parse_status: 'structured', confidence: 0.3,
      stops: !rid && hasStops ? entityStops('affected') : [] }));
  }

  return {
    raw: r, header, description, kind, facility, needs_reroute, daily_window,
    active_from: rawStart, active_until: cleanEnd(source, rawEnd), impacts,
  };
}
