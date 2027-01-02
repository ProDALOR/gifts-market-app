import {
  Fragment,
  useCallback,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import type { ReactNode } from "react";
import { GiftGridSkeleton } from "./gift-grid-skeleton";
type Range = { start: number; end: number; top: number; bottom: number };
function rowsRange(
  length: number,
  columns: number,
  stride: number,
  gap: number,
  start: number,
  end: number,
): Range {
  const rows = Math.ceil(length / columns);
  start = Math.max(0, Math.min(start, rows));
  end = Math.max(start, Math.min(end, rows));
  return {
    start: Math.min(length, start * columns),
    end: Math.min(length, end * columns),
    top: start * stride - (start === end && start > 0 && length ? gap : 0),
    bottom: Math.max(0, rows - end) * stride,
  };
}
type Anchor = { key: string; index: number; offset: number };
function locateAnchor<T>(
  orders: T[],
  previous: T[],
  { key, index: old }: Anchor,
  keyOf: (item: T, index: number) => string,
) {
  // Most frames only change a price. Check the saved slot before searching other rows.
  if (old < orders.length && keyOf(orders[old], old) === key) return old;
  const index = orders.findIndex((order, i) => keyOf(order, i) === key);
  if (index >= 0 || !orders.length) return index;
  const keys = new Map<string, number>();
  for (let i = 0; i < orders.length; i++) keys.set(keyOf(orders[i], i), i);

  for (let i = Math.max(0, old); i < previous.length; i++) {
    const next = keys.get(keyOf(previous[i], i));
    if (next !== undefined) return next;
  }
  for (let i = old - 1; i >= 0; i--) {
    const next = keys.get(keyOf(previous[i], i));
    if (next !== undefined) return next;
  }
  return 0;
}
/** Window rows, not individual cards, so columns and scroll geometry stay stable. */
export function VirtualGiftGrid<T>({
  orders,
  render,
  keyOf,
  anchorByPosition = false,
  className = "",
  label = "Gifts",
  busy,
  placeholder,
  visible,
  followHead,
}: {
  orders: T[];
  render: (item: T, index: number) => ReactNode;
  keyOf: (item: T, index: number) => string;
  anchorByPosition?: boolean;
  className?: string;
  label?: string;
  busy: boolean;
  placeholder?: ReactNode;
  visible: (start: number, end: number, anchor?: number) => void;
  /** Keep the newest row in view when the grid starts inside the viewport. */
  followHead?: (atHead: boolean) => void;
}) {
  const anchorKey = useCallback(
    (item: T, index: number) =>
      anchorByPosition ? String(index) : keyOf(item, index),
    [keyOf, anchorByPosition],
  );
  const host = useRef<HTMLUListElement>(null);
  const anchor = useRef<Anchor | undefined>(undefined);
  const geometry = useRef({ columns: 3, stride: 118, gap: 6 });
  const [range, setRange] = useState({ start: 0, end: 30, top: 0, bottom: 0 });
  const previous = useRef(orders);
  const reported = useRef({ start: -1, end: -1, anchor: -1 });
  const saved = anchor.current;
  const nextAnchor =
    previous.current !== orders && saved
      ? anchorByPosition
        ? Math.min(saved.index, orders.length - 1)
        : locateAnchor(orders, previous.current, saved, anchorKey)
      : -1;
  let rendered = orders.length
    ? range
    : { start: 0, end: 0, top: 0, bottom: 0 };
  if (nextAnchor >= 0 && saved) {
    const { columns, stride, gap } = geometry.current;
    const old = saved.index;
    const shift =
      Math.floor(nextAnchor / columns) - Math.floor(Math.max(0, old) / columns);
    // Rebase before React commits the new data, so visible keys never unmount
    // under obsolete virtual row indices and restart their artwork.
    rendered = rowsRange(
      orders.length,
      columns,
      stride,
      gap,
      Math.floor(range.start / columns) + shift,
      Math.ceil(range.end / columns) + shift,
    );
  }
  const measure = useCallback(
    (layoutChanged: boolean) => {
      const element = host.current;
      if (!element) return;
      if (!orders.length) {
        anchor.current = undefined;
        followHead?.(element.getBoundingClientRect().top >= 0);
        return;
      }
      const saved = anchor.current;
      if (layoutChanged) {
        const style = getComputedStyle(element);
        const columns = style.gridTemplateColumns.split(" ").length;
        const gap = parseFloat(style.rowGap);
        const stride = parseFloat(style.gridAutoRows) + gap;
        if (!stride || !Number.isFinite(stride)) return;
        if (
          saved &&
          (geometry.current.columns !== columns ||
            geometry.current.stride !== stride)
        ) {
          const index =
            saved.index < orders.length &&
            anchorKey(orders[saved.index], saved.index) === saved.key
              ? saved.index
              : orders.findIndex(
                  (order, i) => anchorKey(order, i) === saved.key,
                );
          if (index >= 0) {
            const offset =
              element.getBoundingClientRect().top +
              Math.floor(index / columns) * stride;
            window.scrollBy({
              top: offset - saved.offset,
              behavior: "instant",
            });
          }
        }
        geometry.current = { columns, stride, gap };
      }
      const { columns, stride, gap } = geometry.current;
      const top = element.getBoundingClientRect().top;
      const atHead = top >= 0;
      const first = Math.max(0, Math.floor(-top / stride));
      const viewportRows = Math.ceil(innerHeight / stride);
      // Give cold SVGs/symbols time to load while keeping the mounted image set bounded.
      const overscan = Math.max(
        2,
        Math.min(8, Math.floor((48 / columns - viewportRows) / 2)),
      );
      const startRow = Math.min(
        Math.ceil(orders.length / columns),
        Math.max(0, first - overscan),
      );
      const endRow = Math.max(
        startRow,
        Math.min(
          Math.ceil(orders.length / columns),
          Math.ceil((innerHeight - top) / stride) + overscan,
        ),
      );
      const next = rowsRange(
        orders.length,
        columns,
        stride,
        gap,
        startRow,
        endRow,
      );
      setRange((old) =>
        old.start === next.start &&
        old.end === next.end &&
        old.top === next.top &&
        old.bottom === next.bottom
          ? old
          : next,
      );
      const rowStart = first * columns;
      // Keep the same gift when a wider row starts with an earlier sibling.
      let index = rowStart;
      if (saved) {
        const end = Math.min(rowStart + columns, orders.length);
        for (let i = rowStart; i < end; i++) {
          if (anchorKey(orders[i], i) === saved.key) {
            index = i;
            break;
          }
        }
      }
      const point = Math.min(orders.length - 1, index);
      const last = reported.current;
      if (
        layoutChanged ||
        last.start !== next.start ||
        last.end !== next.end ||
        last.anchor !== point
      ) {
        reported.current = { start: next.start, end: next.end, anchor: point };
        visible(next.start, next.end, point);
      }
      // Other grids retain their first visible row when scrolled below the header.
      anchor.current =
        (!atHead || (!followHead && window.scrollY > 0)) &&
        index < orders.length
          ? {
              index,
              key: anchorKey(orders[index], index),
              offset: top + first * stride,
            }
          : undefined;
      followHead?.(atHead);
    },
    [orders, visible, anchorKey, followHead],
  );
  useLayoutEffect(() => {
    const saved = anchor.current;
    if (saved && host.current && previous.current !== orders) {
      const index = nextAnchor;
      if (index >= 0) {
        const { columns, stride } = geometry.current;
        const offset =
          host.current.getBoundingClientRect().top +
          Math.floor(index / columns) * stride;
        window.scrollBy({ top: offset - saved.offset, behavior: "instant" });
      }
    }
    previous.current = orders;
    measure(true);
    let frame = 0;
    let layoutChanged = false;
    const schedule = (resize: boolean) => {
      layoutChanged ||= resize;
      if (!frame)
        frame = requestAnimationFrame(() => {
          frame = 0;
          const refresh = layoutChanged;
          layoutChanged = false;
          measure(refresh);
        });
    };
    const onScroll = () => schedule(false);
    const onResize = () => schedule(true);
    const observer = new ResizeObserver(onResize);
    if (host.current) observer.observe(host.current);
    window.addEventListener("scroll", onScroll, { passive: true });
    window.addEventListener("resize", onResize);
    return () => {
      observer.disconnect();
      cancelAnimationFrame(frame);
      window.removeEventListener("scroll", onScroll);
      window.removeEventListener("resize", onResize);
    };
  }, [orders, measure]);
  return (
    <ul
      ref={host}
      className={`gift-grid ${className}`}
      data-order-count={orders.length}
      aria-label={label}
      aria-busy={busy}
      style={{ paddingTop: rendered.top, paddingBottom: rendered.bottom }}
    >
      {orders.slice(rendered.start, rendered.end).map((item, index) => (
        <Fragment key={keyOf(item, rendered.start + index)}>
          {render(item, rendered.start + index)}
        </Fragment>
      ))}
      {!orders.length && busy && (placeholder ?? <GiftGridSkeleton />)}
    </ul>
  );
}
