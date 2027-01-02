function canonicalSlug(value: string | null | undefined): string | undefined {
  if (!value || value.length > 512) return;
  const match = value.match(/^([a-zA-Z0-9]{1,128})-([0-9]+)$/);
  if (!match || +match[2] < 1 || +match[2] > 0xffffffff) return;
  return `${match[1]}-${+match[2]}`;
}
/** Gift lookups are case insensitive. */
export const normalizeSlug = (value: string | null | undefined) =>
  canonicalSlug(value)?.toLowerCase();
export const sameSlug = (a: string | null | undefined, b: string) =>
  !!normalizeSlug(a) && normalizeSlug(a) === normalizeSlug(b);

/** Match the gift URL formats the valuation service accepts. */
export function giftSlugFromInput(input: string): string | undefined {
  let slug = input.trim();
  if (slug.length > 512) return;
  if (/[/:]/.test(slug)) {
    try {
      const url = new URL(
        /^(t\.me|telegram\.me)\//i.test(slug) ? `https://${slug}` : slug,
      );
      if (
        !["https:", "http:"].includes(url.protocol) ||
        !["t.me", "telegram.me"].includes(url.hostname) ||
        url.username ||
        url.password ||
        url.port ||
        !url.pathname.startsWith("/nft/")
      )
        return;
      slug = url.pathname.slice("/nft/".length);
    } catch {
      return;
    }
  }
  return canonicalSlug(slug);
}

export const giftPagePath = (slug?: string) =>
  slug ? `/gift/${encodeURIComponent(slug)}` : "/gift";

/** The lookup also accepts links copied by the app, without opening foreign URLs. */
export function giftSlugForLookup(input: string, origin: string) {
  if (input.length > 512) return;
  const slug = giftSlugFromInput(input);
  if (slug) return slug;
  try {
    const url = new URL(input, origin);
    if (url.origin !== origin || url.username || url.password) return;
    const path = /^\/gift\/([^/]+)\/?$/.exec(url.pathname);
    if (path) return canonicalSlug(path[1]);
  } catch {
    return;
  }
}
