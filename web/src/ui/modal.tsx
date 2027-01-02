import { useHistorySlot, useNavigationBack } from "../app/navigation";
import { CloseIcon } from "./icons";
import { useLayoutEffect, useRef } from "react";
import type { ReactNode } from "react";
import { usePreviewEnvironment } from "../previews/preview-environment";
import { useSheetSwipe } from "./use-sheet-swipe";

export function Modal({
  close,
  back,
  children,
  label,
  describedBy,
  className,
  heading,
  closeLabel,
  viewportClose = false,
  swipeToClose = false,
  scrollKey,
}: {
  close: () => void;
  back?: () => void;
  children: ReactNode;
  label: string;
  describedBy?: string;
  className: string;
  heading?: string;
  closeLabel: string;
  viewportClose?: boolean;
  swipeToClose?: boolean;
  scrollKey?: string;
}) {
  const scrolls = useHistorySlot<
    Map<string, { sheet: number; content: number }>
  >("modal.scrolls", () => new Map());
  const activeScrollKey = useRef(scrollKey);
  const dialog = useRef<HTMLDialogElement>(null);
  const closeAction = useRef(close);
  const animation = useRef<Animation | undefined>(undefined);
  const phase = useRef<"open" | "closing" | "closed" | "unmounted">(
    "unmounted",
  );
  const { pageVisible, reducedMotion } = usePreviewEnvironment();
  const motion = pageVisible && !reducedMotion;
  closeAction.current = close;
  const finish = () => {
    if (phase.current !== "closing") return;
    phase.current = "closed";
    closeAction.current();
  };
  const dismiss = () => {
    const element = dialog.current;
    if (!element || phase.current !== "open") return;
    if (back) {
      if (element.dataset.swipeDismiss) {
        delete element.dataset.swipeDismiss;
        element
          .querySelector<HTMLElement>(":scope > .modal-sheet")
          ?.style.removeProperty("transform");
      }
      back();
      return;
    }
    phase.current = "closing";
    animation.current?.cancel();
    if (!motion || !element.animate) return finish();
    element.dataset.closing = "true";
    const swipe = element.dataset.swipeDismiss === "true";
    const sheet = swipe
      ? element.querySelector<HTMLElement>(":scope > .modal-sheet")
      : null;
    const target = sheet ?? element;
    const exit = target.animate(
      [
        {
          opacity: 1,
          ...(sheet
            ? { transform: getComputedStyle(sheet).transform }
            : viewportClose
              ? {}
              : { transform: "translateY(0)" }),
        },
        {
          opacity: 0,
          ...(sheet
            ? { transform: `translate3d(0, ${element.offsetHeight + 24}px, 0)` }
            : viewportClose
              ? {}
              : { transform: "translateY(8px)" }),
        },
      ],
      {
        duration: swipe ? 180 : 140,
        easing: swipe ? "cubic-bezier(.2,.7,.2,1)" : "ease-in",
        fill: "forwards",
      },
    );
    exit.id = "modal-exit";
    animation.current = exit;
    void exit.finished.then(finish, () => {});
  };
  useLayoutEffect(() => {
    const element = dialog.current;
    const previous = document.activeElement;
    phase.current = "open";
    element?.showModal();
    if (element?.animate && motion) {
      const enter = element.animate(
        [
          {
            opacity: 0,
            ...(viewportClose ? {} : { transform: "translateY(12px)" }),
          },
          {
            opacity: 1,
            ...(viewportClose ? {} : { transform: "translateY(0)" }),
          },
        ],
        { duration: 180, easing: "cubic-bezier(.2,.7,.2,1)" },
      );
      enter.id = "modal-enter";
      animation.current = enter;
    }
    return () => {
      const key = activeScrollKey.current;
      if (element && key) {
        scrolls.current.delete(key);
        scrolls.current.set(key, {
          sheet: element.scrollTop,
          content: element.querySelector(".detail-content")?.scrollTop ?? 0,
        });
        while (scrolls.current.size > 4)
          scrolls.current.delete(scrolls.current.keys().next().value!);
      }
      phase.current = "unmounted";
      animation.current?.cancel();
      element?.close();
      if (previous instanceof HTMLElement && previous.isConnected)
        previous.focus({ preventScroll: true });
    };
  }, []);
  // A link may resolve after the dialog opens. Restore once its content exists.
  useLayoutEffect(() => {
    activeScrollKey.current = scrollKey;
    const element = dialog.current;
    const saved = scrollKey && scrolls.current.get(scrollKey);
    if (!element || !saved) return;
    element.scrollTop = saved.sheet;
    const content = element.querySelector(".detail-content");
    if (content) content.scrollTop = saved.content;
  }, [scrollKey, scrolls]);
  useLayoutEffect(() => {
    if (!motion) {
      animation.current?.cancel();
      if (phase.current === "closing") finish();
    }
  }, [pageVisible, reducedMotion]);
  useNavigationBack(true, dismiss, 20);
  useSheetSwipe(
    dialog,
    swipeToClose,
    motion,
    () => phase.current === "open",
    dismiss,
  );
  const closeButton = (
    <button
      className="modal-close"
      aria-label={back ? "Back to sales" : closeLabel}
      title={back ? "Back to sales" : closeLabel}
      onClick={dismiss}
      autoFocus
    >
      {back ? (
        <svg
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="2"
          strokeLinecap="round"
          strokeLinejoin="round"
          aria-hidden="true"
        >
          <path d="m14 5-7 7 7 7" />
        </svg>
      ) : (
        <CloseIcon />
      )}
    </button>
  );
  return (
    <dialog
      ref={dialog}
      className={`modal ${className}${viewportClose ? " modal-viewport-close" : ""}${swipeToClose ? " modal-swipe" : ""}`}
      aria-label={label}
      aria-describedby={describedBy}
      onCancel={(event) => {
        event.stopPropagation();
        event.preventDefault();
        dismiss();
      }}
      onClickCapture={(event) => {
        if (phase.current === "closing") {
          event.preventDefault();
          event.stopPropagation();
        }
      }}
      onClick={(event) => {
        if (event.target !== event.currentTarget) return;
        const box = event.currentTarget.getBoundingClientRect();
        if (
          event.clientY < box.top ||
          event.clientY > box.bottom ||
          event.clientX < box.left ||
          event.clientX > box.right
        )
          dismiss();
      }}
    >
      {heading ? (
        <header className="modal-heading">
          <h3>{heading}</h3>
          {closeButton}
        </header>
      ) : (
        closeButton
      )}
      {swipeToClose ? <div className="modal-sheet">{children}</div> : children}
    </dialog>
  );
}
