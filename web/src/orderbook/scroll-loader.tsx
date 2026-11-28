import { useEffect, useRef } from "react";
export function ScrollLoader({
  loading,
  hasMore,
  disabled,
  loadMore,
}: {
  loading: boolean;
  hasMore: boolean;
  disabled: boolean;
  loadMore: () => void;
}) {
  const sentinel = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (loading || !hasMore || disabled || !sentinel.current) return;
    let lastY = window.scrollY,
      lastTouchY = 0,
      frame = 0,
      intentUntil = 0;
    const check = () => {
      frame = 0;
      if (document.querySelector("dialog[open]")) return;
      const bounds = sentinel.current?.getBoundingClientRect();
      if (
        bounds &&
        bounds.top <= window.innerHeight + 300 &&
        bounds.bottom >= 0
      )
        loadMore();
    };
    const schedule = () => {
      if (!frame) frame = requestAnimationFrame(check);
    };
    const intent = () => {
      intentUntil = performance.now() + 1000;
      schedule();
    };
    const insideControls = (event: Event) =>
      event.target instanceof Element &&
      !!event.target.closest(
        "[data-scroll-container], dialog, [role=dialog], [role=listbox]",
      );
    const scroll = () => {
      const y = window.scrollY;
      if (y > lastY && performance.now() < intentUntil) schedule();
      lastY = y;
    };
    const wheel = (event: WheelEvent) => {
      if (!insideControls(event) && event.deltaY > 0) intent();
    };
    const touchStart = (event: TouchEvent) => {
      if (insideControls(event)) return;
      lastTouchY = event.touches[0]?.clientY ?? 0;
    };
    const touchMove = (event: TouchEvent) => {
      if (insideControls(event)) return;
      const y = event.touches[0]?.clientY ?? lastTouchY;
      if (y < lastTouchY) intent();
      lastTouchY = y;
    };
    const key = (event: KeyboardEvent) => {
      if (
        event.defaultPrevented ||
        event.ctrlKey ||
        event.metaKey ||
        event.altKey ||
        event.shiftKey ||
        insideControls(event)
      )
        return;
      if (
        event.target instanceof Element &&
        event.target.closest("input, textarea, select, [contenteditable=true]")
      )
        return;
      if (["ArrowDown", "PageDown", "End", " "].includes(event.key)) intent();
    };
    const pointerDown = (event: PointerEvent) => {
      if (
        event.pointerType === "mouse" &&
        event.clientX >= document.documentElement.clientWidth - 18 &&
        !insideControls(event)
      )
        intentUntil = Infinity; // Scrollbar dragging is user input too.
    };
    const pointerUp = () => {
      if (intentUntil === Infinity) intentUntil = performance.now() + 1000;
    };
    window.addEventListener("keydown", key);
    window.addEventListener("pointerdown", pointerDown, { passive: true });
    window.addEventListener("pointerup", pointerUp, { passive: true });
    window.addEventListener("pointercancel", pointerUp, { passive: true });
    window.addEventListener("touchstart", touchStart, { passive: true });
    window.addEventListener("touchmove", touchMove, { passive: true });
    window.addEventListener("scroll", scroll, { passive: true });
    window.addEventListener("wheel", wheel, { passive: true });
    return () => {
      window.removeEventListener("keydown", key);
      window.removeEventListener("pointerdown", pointerDown);
      window.removeEventListener("pointerup", pointerUp);
      window.removeEventListener("pointercancel", pointerUp);
      window.removeEventListener("touchstart", touchStart);
      window.removeEventListener("touchmove", touchMove);
      window.removeEventListener("scroll", scroll);
      window.removeEventListener("wheel", wheel);
      cancelAnimationFrame(frame);
    };
  }, [loading, hasMore, disabled, loadMore]);
  if (!loading && !hasMore) return null;
  return (
    <div ref={sentinel} className="scroll-loader" role="status">
      {loading
        ? "Loading more gifts…"
        : disabled
          ? "Loading paused — retry above"
          : "Scroll for more"}
    </div>
  );
}
