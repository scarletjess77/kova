/**
 * Two-letter country code from a node name. Handles flag emoji (🇳🇱), leading codes
 * ("NL Amsterdam", "NL-01") and common country names in English and Russian.
 */
const NAMES: Record<string, string> = {
  netherlands: 'NL', нидерланды: 'NL', germany: 'DE', германия: 'DE', finland: 'FI', финляндия: 'FI',
  poland: 'PL', польша: 'PL', sweden: 'SE', швеция: 'SE', 'united kingdom': 'GB', britain: 'GB', великобритания: 'GB',
  turkey: 'TR', türkiye: 'TR', турция: 'TR', 'united states': 'US', usa: 'US', сша: 'US', japan: 'JP', япония: 'JP',
  singapore: 'SG', сингапур: 'SG', france: 'FR', франция: 'FR', estonia: 'EE', эстония: 'EE', latvia: 'LV', латвия: 'LV',
  lithuania: 'LT', литва: 'LT', kazakhstan: 'KZ', казахстан: 'KZ', russia: 'RU', россия: 'RU', canada: 'CA', канада: 'CA',
  switzerland: 'CH', швейцария: 'CH', austria: 'AT', австрия: 'AT', 'hong kong': 'HK', гонконг: 'HK',
};

const countryPatterns = Object.entries(NAMES).map(([name, code]) => ({
  pattern: new RegExp(`(?:^|[^\\p{Alphabetic}])${name}(?!\\p{Alphabetic})`, 'u'),
  code,
}));

export function countryCode(name: string): string | null {
  const flag = [...name].map((c) => c.codePointAt(0)!).filter((cp) => cp >= 0x1f1e6 && cp <= 0x1f1ff);
  if (flag.length >= 2) return String.fromCharCode(flag[0] - 0x1f1e6 + 65, flag[1] - 0x1f1e6 + 65);
  const lead = name.trim().match(/^([A-Z]{2})(?:[\s\-_|·.]|\d|$)/);
  if (lead) return lead[1];
  const lower = name.toLowerCase();
  for (const { pattern, code } of countryPatterns) if (pattern.test(lower)) return code;
  return null;
}
