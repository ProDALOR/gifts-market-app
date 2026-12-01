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
function locateAnchor<T>(
  orders: T[],
  previous: T[],
  key: string,
  keyOf: (item: T) => string,
) {
  const index = orders.findIndex((order) => keyOf(order) === key);
  if (index >= 0 || !orders.length) return index;
  const keys = new Map(orders.map((order, index) => [keyOf(order), index]));
  const old = previous.findIndex((order) => keyOf(order) === key);
  const nearby = [
    ...previous.slice(Math.max(0, old)),
    ...previous.slice(0, Math.max(0, old)).reverse(),
  ];
  return (
    nearby
      .map((order) => keys.get(keyOf(order)))
      .find((index) => index !== undefined) ?? 0
  );
}
/** Window rows, not individual cards, so columns and scroll geometry stay stable. */
export function VirtualGiftGrid<T>({
  orders,
  render,
  keyOf,
  className = "",
  label = "Gifts",
  busy,
  placeholder,
  visible,
  followHead,
}: {
  orders: T[];
  render: (item: T, index: number) => ReactNode;
  keyOf: (item: T) => string;
  className?: string;
  label?: string;
  busy: boolean;
  placeholder?: ReactNode;
  visible: (start: number, end: number, anchor?: number) => void;
  /** Keep the newest row in view when the grid starts inside the viewport. */
  followHead?: (atHead: boolean) => void;
}) {
  const host = useRef<HTMLUListElement>(null);
  const anchor = useRef<{ key: string; offset: number } | undefined>(undefined);
  const geometry = useRef({ columns: 3, stride: 118, gap: 6 });
  const [range, setRange] = useState({ start: 0, end: 30, top: 0, bottom: 0 });
  const previous = useRef(orders);
  const saved = anchor.current;
  const nextAnchor =
    previous.current !== orders && saved
      ? locateAnchor(orders, previous.current, saved.key, keyOf)
      : -1;
  let rendered = orders.length
    ? range
    : { start: 0, end: 0, top: 0, bottom: 0 };
  if (nextAnchor >= 0 && saved) {
    const { columns, stride, gap } = geometry.current;
    const old = previous.current.findIndex(
      (order) => keyOf(order) === saved.key,
    );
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
          const index = orders.findIndex((order) => keyOf(order) === saved.key);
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
      const savedOffset = saved
        ? orders
            .slice(rowStart, rowStart + columns)
            .findIndex((order) => keyOf(order) === saved.key)
        : -1;
      // Keep the same gift when a wider row starts with an earlier sibling.
      const index = rowStart + Math.max(0, savedOffset);
      visible(next.start, next.end, Math.min(orders.length - 1, index));
      // Other grids retain their first visible row when scrolled below the header.
      anchor.current =
        (!atHead || (!followHead && window.scrollY > 0)) && orders[index]
          ? { key: keyOf(orders[index]), offset: top + first * stride }
          : undefined;
      followHead?.(atHead);
    },
    [orders, visible, keyOf, followHead],
  );
  useLayoutEffect(() => {
    const saved = anchor.current;
    if (saved && host.current && previous.current !== orders) {
      const index = locateAnchor(orders, previous.current, saved.key, keyOf);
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
        <Fragment key={keyOf(item)}>
          {render(item, rendered.start + index)}
        </Fragment>
      ))}
      {!orders.length && busy && (placeholder ?? <GiftGridSkeleton />)}
    </ul>
  );
}
