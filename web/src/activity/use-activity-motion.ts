import { useLayoutEffect, useRef, type RefObject } from "react";
import { usePreviewEnvironment } from "../previews/preview-environment";
import type { ActivityRow } from "./model";

/** Animate arrivals at the head only. Windowing, paging and reopening groups
 * must not make existing cards look like new events. */
export function useActivityMotion(
  host: RefObject<HTMLElement | null>,
  rows: ActivityRow[],
  ready: boolean,
) {
  const { reducedMotion, pageVisible } = usePreviewEnvironment();
  const previous = useRef<ActivityRow[] | undefined>(undefined);
  useLayoutEffect(() => {
    const old = previous.current;
    previous.current = ready ? rows : undefined;
    if (
      !old ||
      !ready ||
      !rows.length ||
      old[0]?.event.id === rows[0].event.id ||
      reducedMotion ||
      !pageVisible ||
      !host.current ||
      host.current.getBoundingClientRect().top < 0
    )
      return;

    const seen = new Set(old.slice(0, 48).map((row) => row.event.id));
    const cards = host.current.querySelectorAll<HTMLElement>(
      ".activity-card-trigger",
    );
    for (let i = 0; i < Math.min(cards.length, rows.length, 12); i++) {
      const card = cards[i];
      const row = rows[i];
      if (seen.has(row.event.id)) break;
      if (card.dataset.activityId !== row.key || !card.animate) continue;
      card.animate(
        [
          { opacity: 0.55, translate: "0 -6px" },
          { opacity: 1, translate: "0 0" },
        ],
        { duration: 190, easing: "ease-out" },
      );
      if (card.dataset.direction) {
        card.querySelector(".activity-current")?.animate(
          [
            {
              backgroundColor: getComputedStyle(card)
                .getPropertyValue("--quote-flash")
                .trim(),
            },
            { backgroundColor: "transparent" },
          ],
          { duration: 320, easing: "ease-out" },
        );
      }
    }
  }, [rows, ready, reducedMotion, pageVisible, host]);
}
