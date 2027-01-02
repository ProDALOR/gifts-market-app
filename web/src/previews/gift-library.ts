import { giftSlugFromInput } from "../valuation/slug.ts";

export type GiftLibrary = { recent: string[]; favorites: string[] };
export const favoriteLimit = 200;
const recentLimit = 24;
const empty = (): GiftLibrary => ({ recent: [], favorites: [] });

// Store only public identifiers. Never cache prices, ownership or account data here.
export function readGiftLibrary(key: string): GiftLibrary {
  try {
    const value = JSON.parse(localStorage.getItem(key) || "{}");
    const read = (entries: unknown, limit: number) => {
      const seen = new Set<string>();
      const slugs: string[] = [];
      if (Array.isArray(entries))
        for (const item of entries) {
          const slug = typeof item === "string" && giftSlugFromInput(item);
          if (!slug || seen.has(slug.toLowerCase())) continue;
          seen.add(slug.toLowerCase());
          slugs.push(slug);
          if (slugs.length === limit) break;
        }
      return slugs;
    };
    return {
      recent: read(value.recent, recentLimit),
      favorites: read(value.favorites, favoriteLimit),
    };
  } catch {
    return empty();
  }
}

export function updateGifts(
  library: GiftLibrary,
  action: "view" | "favorite" | "clear",
  input = "",
): GiftLibrary {
  if (action === "clear") return { ...library, recent: [] };
  const slug = giftSlugFromInput(input);
  if (!slug) return library;
  if (action === "view" && library.recent[0] === slug) return library;
  const remove = (entries: string[]) =>
    entries.filter((item) => item.toLowerCase() !== slug.toLowerCase());
  if (action === "view")
    return {
      ...library,
      recent: [slug, ...remove(library.recent)].slice(0, recentLimit),
    };
  const remaining = remove(library.favorites);
  if (remaining.length < library.favorites.length)
    return { ...library, favorites: remaining };
  if (remaining.length >= favoriteLimit) return library;
  return { ...library, favorites: [slug, ...remaining] };
}
