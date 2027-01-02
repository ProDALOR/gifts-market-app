import { useCallback, useEffect, useState, useRef } from "react";
import { useOptionalSession } from "../app/session";
import { usePageSlot } from "../app/navigation";
import { targetWebsiteUrl } from "../targets";
import {
  favoriteLimit,
  readGiftLibrary,
  updateGifts,
  type GiftLibrary,
} from "./gift-library";

export function useGiftLibrary() {
  const key =
    "igifts.gifts." + (useOptionalSession()?.identity?.user.id ?? "guest");
  const cache = usePageSlot<GiftLibrary>("shortcuts:" + key, () =>
    readGiftLibrary(key),
  );
  const [, refresh] = useState(0);
  useEffect(() => {
    function sync(event: StorageEvent) {
      if (event.key !== key && event.key !== null) return;
      cache.current = readGiftLibrary(key);
      refresh((v) => v + 1);
    }
    window.addEventListener("storage", sync);
    return () => window.removeEventListener("storage", sync);
  }, [cache, key]);
  const update = useCallback(
    (action: Parameters<typeof updateGifts>[1], slug?: string) => {
      const next = updateGifts(cache.current, action, slug);
      if (next === cache.current) return false;
      cache.current = next;
      try {
        localStorage.setItem(key, JSON.stringify(next));
      } catch {
        /* In-memory shortcuts still work in private WebViews. */
      }
      refresh((v) => v + 1);
      return true;
    },
    [cache, key],
  );
  return { library: cache.current, update };
}

export function BookmarkIcon({ active }: { active: boolean }) {
  return (
    <svg
      viewBox="0 0 24 24"
      width="19"
      height="19"
      fill={active ? "currentColor" : "none"}
      stroke="currentColor"
      strokeWidth="1.9"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M6 3h12a1 1 0 0 1 1 1v17l-7-4.5L5 21V4a1 1 0 0 1 1-1Z" />
    </svg>
  );
}

export function useCopyFeedback() {
  const [message, setMessage] = useState("");
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  useEffect(() => () => clearTimeout(timer.current), []);
  function notify(text: string) {
    clearTimeout(timer.current);
    setMessage(text);
    timer.current = setTimeout(() => setMessage(""), 2200);
  }
  async function copy(text: string, success: string) {
    try {
      await navigator.clipboard.writeText(text);
      notify(success);
    } catch {
      notify("Clipboard unavailable");
    }
  }
  return { message, notify, copy };
}

export function GiftShortcuts({
  slug,
  currency,
  feedback,
}: {
  slug: string;
  currency: string;
  feedback: ReturnType<typeof useCopyFeedback>;
}) {
  const { library, update } = useGiftLibrary();
  const origin = useOptionalSession()?.config?.public_url || location.origin;
  const saved = library.favorites.some(
    (item) => item.toLowerCase() === slug.toLowerCase(),
  );
  useEffect(() => {
    update("view", slug);
  }, [slug, update]);
  const label = saved ? "Remove from favorites" : "Add to favorites";
  return (
    <div className="gift-shortcuts">
      <button
        type="button"
        title={label}
        aria-label={label}
        aria-pressed={saved}
        onClick={() => {
          if (!update("favorite", slug))
            feedback.notify("Favorites full (" + favoriteLimit + ")");
          else
            feedback.notify(
              saved ? "Removed from favorites" : "Saved to favorites",
            );
        }}
      >
        <BookmarkIcon active={saved} />
      </button>
      <button
        type="button"
        title="Copy gift link"
        aria-label="Copy gift link"
        onClick={() => {
          try {
            const link = targetWebsiteUrl(
              { type: "gift", slug, currency_id: currency },
              origin,
            );
            void feedback.copy(link, "Gift link copied");
          } catch {
            feedback.notify("Gift link unavailable");
          }
        }}
      >
        <svg
          viewBox="0 0 24 24"
          width="19"
          height="19"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.9"
          strokeLinecap="round"
          aria-hidden="true"
        >
          <path d="m10 14 4-4m-5.5 1-3 3a4 4 0 0 0 5.6 5.6l3-3M15.5 13l3-3a4 4 0 0 0-5.6-5.6l-3 3" />
        </svg>
      </button>
    </div>
  );
}
