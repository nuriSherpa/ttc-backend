// Text cleanup and small text parsers shared by the alert normalizer.
const CP1252: Record<number, number> = {
  0x20ac: 0x80, 0x201a: 0x82, 0x0192: 0x83, 0x201e: 0x84, 0x2026: 0x85, 0x2020: 0x86, 0x2021: 0x87,
  0x02c6: 0x88, 0x2030: 0x89, 0x0160: 0x8a, 0x2039: 0x8b, 0x0152: 0x8c, 0x017d: 0x8e, 0x2018: 0x91,
  0x2019: 0x92, 0x201c: 0x93, 0x201d: 0x94, 0x2022: 0x95, 0x2013: 0x96, 0x2014: 0x97, 0x02dc: 0x98,
  0x2122: 0x99, 0x0161: 0x9a, 0x203a: 0x9b, 0x0153: 0x9c, 0x017e: 0x9e, 0x0178: 0x9f,
};

/** Repairs UTF-8 text that was decoded as Windows-1252 ("\u00e2\u20ac\u201c" -> "\u2013"). No-op for clean text. */
export function fixMojibake(s: string): string {
  if (!/\u00e2\u20ac|\u00c3[\u0080-\u00bf]|\u00c2[\u00a0-\u00bf]/.test(s)) return s;
  const bytes: number[] = [];
  for (const ch of s) {
    const cp = ch.codePointAt(0)!;
    if (cp <= 0xff) bytes.push(cp);
    else if (CP1252[cp] !== undefined) bytes.push(CP1252[cp]!);
    else return s;
  }
  const fixed = Buffer.from(bytes).toString('utf8');
  return fixed.includes('\ufffd') ? s : fixed;
}

const CSS_BLOCK_RE = /\.[A-Za-z_][\w-]*(?:\s+[a-z]+)?\s*\{[^}]*\}/g; // GO French text carries CSS
const TAG_RE = /<[^>]+>/g;
// NBSP, figure space, narrow NBSP, zero-width space (written as escapes so copy/paste can't flatten them)
const ODD_SPACE_RE = /[\u00a0\u2007\u202f\u200b]/g;

/** Strips markup/CSS, decodes entities, fixes spacing. Returns null for empty text. */
export function cleanText(s: string | null | undefined): string | null {
  if (s == null) return null;
  const t = fixMojibake(s)
    .replace(CSS_BLOCK_RE, ' ')
    .replace(TAG_RE, ' ')
    .replace(/&nbsp;/gi, ' ')
    .replace(/&lt;/gi, '<')
    .replace(/&gt;/gi, '>')
    .replace(/&quot;/gi, '"')
    .replace(/&#39;|&apos;/gi, "'")
    .replace(/&amp;/gi, '&')
    .replace(ODD_SPACE_RE, ' ')
    .replace(/([a-z0-9)])\.([A-Z][a-z])/g, '$1. $2') // "p.m.After" -> "p.m. After"
    .replace(/[ \t]+/g, ' ')
    .replace(/ *\n */g, '\n')
    .replace(/\n{3,}/g, '\n\n')
    .trim();
  return t || null;
}

function parseClock(s: string): string | null {
  const m = /^\s*(\d{1,2}):(\d{2})\s*([ap])/.exec(s);
  if (!m) return null;
  let h = Number(m[1]);
  const min = m[2]!;
  if (m[3] === 'p' && h < 12) h += 12;
  else if (m[3] === 'a' && h === 12) h = 0;
  if (h > 23) return null;
  return `${String(h).padStart(2, '0')}:${min}`;
}

/** Time the TTC says normal service resumes after a nightly closure (Toronto local). */
export const NIGHTLY_RESUME = '06:00';

/** "... starting 11:59 p.m., nightly ..." -> "23:59-06:00". Text must be lower-cased. */
export function nightlyWindow(t: string): string | null {
  if (!t.includes('nightly')) return null;
  const i = t.indexOf('starting ');
  if (i < 0) return null;
  const start = parseClock(t.slice(i + 9));
  return start ? `${start}-${NIGHTLY_RESUME}` : null;
}

const WORD_NUM: Record<string, number> = { one: 1, two: 2, three: 3, four: 4, five: 5, ten: 10, fifteen: 15, twenty: 20 };

/** "up to two minutes earlier or later" -> 120 */
export function parseDelaySeconds(t: string): number | null {
  const m = /\bup to (\d+|[a-z]+) minutes?\b/i.exec(t);
  if (!m) return null;
  const raw = m[1]!.toLowerCase();
  const n = /^\d+$/.test(raw) ? Number(raw) : WORD_NUM[raw];
  return n ? n * 60 : null;
}

// ── Toronto-local time helpers ──────────────────────────────────────
const TZ = 'America/Toronto';
const fmt = new Intl.DateTimeFormat('en-CA', {
  timeZone: TZ, hourCycle: 'h23', year: 'numeric', month: '2-digit', day: '2-digit',
  hour: '2-digit', minute: '2-digit',
});
function localParts(d: Date) {
  const p: Record<string, string> = {};
  for (const x of fmt.formatToParts(d)) p[x.type] = x.value;
  return { y: +p.year!, mo: +p.month!, d: +p.day!, h: +p.hour!, mi: +p.minute! };
}
function localToUtc(y: number, mo: number, d: number, h: number, mi: number): Date {
  const want = Date.UTC(y, mo - 1, d, h, mi);
  let t = want;
  for (let k = 0; k < 2; k++) {
    const l = localParts(new Date(t));
    t += want - Date.UTC(l.y, l.mo - 1, l.d, l.h, l.mi);
  }
  return new Date(t);
}
const toMin = (hhmm: string) => Number(hhmm.slice(0, 2)) * 60 + Number(hhmm.slice(3, 5));

/**
 * TTC nightly closures end their active period at the START of the last night's closure
 * (e.g. "nightly Mon-Thu", period ends Thursday 23:59). Without extending, Thursday night's
 * closure would be treated as expired. If `end` falls inside a midnight-wrapping window,
 * move it to the end of that window. Otherwise return it unchanged.
 */
export function extendThroughNightlyWindow(end: Date, window: string | null): Date {
  if (!window) return end;
  const [a, b] = window.split('-');
  if (!a || !b) return end;
  const s = toMin(a), e = toMin(b);
  if (e > s) return end; // only midnight-wrapping windows
  const l = localParts(end);
  const m = l.h * 60 + l.mi;
  if (!(m >= s || m < e)) return end;
  const day = new Date(Date.UTC(l.y, l.mo - 1, l.d + (m >= s ? 1 : 0)));
  return localToUtc(day.getUTCFullYear(), day.getUTCMonth() + 1, day.getUTCDate(), Math.floor(e / 60), e % 60);
}
