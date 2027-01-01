// Fixed detector rules mirror src/content_guard.rs. Custom rules are compiled
// and applied by the Rust server before it stores the message.
const stock = [
  /\b(?:AKIA|ASIA|AIDA|AROA|AIPA|ANPA|ANVA|ASCA)[A-Z0-9]{16}\b/,
  /\barn:aws(?:-[a-z0-9-]+)?:[a-z0-9-]+:[a-z0-9-]*:[0-9]*:[^\s|,;]+/,
  /\b[0-9]{12}\b/,
  /\baws[_ -]secret[_ -]access[_ -]key\b\s*[:=]\s*["']?[A-Za-z0-9/+=]{32,}/i,
  /-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----/,
  /\bBearer[ \t]+[A-Za-z0-9._~+/=-]{20,}/i,
  /\b(?:gh[pousr]_[A-Za-z0-9]{25,}|github_pat_[A-Za-z0-9_]{24,}|xox[baprs]-[A-Za-z0-9-]{16,}|sk-(?:proj-)?[A-Za-z0-9_-]{24,})\b/,
  /\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{16,}\b/,
  /\b(?:api[_ -]?key|access[_ -]?token|auth[_ -]?token)\b\s*[:=]\s*["']?[A-Za-z0-9_~+/-]{24,}/i,
  /\b(?:mrn|medical record (?:number|no\.?)|patient (?:id|identifier))\s*[:=#]\s*[A-Z0-9-]{4,}\b/i,
  /\bpatient[ _-]+(?:full[ _-]+)?name\s*[:=]\s*\p{L}[\p{L}'-]+[ \t]+\p{L}/iu,
  /\b(?:dob|date of birth)\s*[:=]\s*\d{1,4}[-/]\d{1,2}[-/]\d{1,4}\b/i,
]

function internalV4(a: number, b: number): boolean {
  return a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 169 && b === 254)
}

function internalIp(line: string): boolean {
  for (const address of line.match(/\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b/g) ?? []) {
    const octets = address.split('.')
    if (octets.every((part) => String(Number(part)) === part && Number(part) <= 255)
        && internalV4(Number(octets[0]), Number(octets[1]))) return true
  }
  for (const fragment of line.match(/[0-9a-f:.]+/gi) ?? []) {
    if (!fragment.includes(':')) continue
    try {
      const ip = new URL(`http://[${fragment.replace(/^\.+|\.+$/g, '')}]`).hostname.slice(1, -1)
      if (/^(?:f[cd][0-9a-f]{2}|fe[89ab][0-9a-f]):/.test(ip)) return true
      const mapped = /^::ffff:([0-9a-f]+):[0-9a-f]+$/.exec(ip)
      if (mapped?.[1]) {
        const first = Number.parseInt(mapped[1], 16)
        if (internalV4(first >> 8, first & 255)) return true
      }
    } catch {
      // A fragment of ordinary text is not an address.
    }
  }
  return false
}

export function hasGuardedContent(text: string): boolean {
  return text.split(/\r?\n/).some((line) => stock.some((pattern) => pattern.test(line)) || internalIp(line))
}
