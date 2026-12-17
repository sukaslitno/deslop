import {
  Children,
  cloneElement,
  createContext,
  isValidElement,
  type HTMLAttributes,
  type MutableRefObject,
  type ReactElement,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";

import { cn } from "@/lib/utils";

const VIEWPORT_PADDING = 8;
const TOOLTIP_OFFSET = 8;
const CLOSE_DELAY_MS = 80;

type TooltipContextValue = {
  open: boolean;
  openTooltip: () => void;
  closeTooltip: () => void;
  scheduleClose: () => void;
  cancelClose: () => void;
  contentId: string;
  triggerRef: MutableRefObject<HTMLElement | null>;
};

const TooltipContext = createContext<TooltipContextValue>({
  open: false,
  openTooltip: () => {},
  closeTooltip: () => {},
  scheduleClose: () => {},
  cancelClose: () => {},
  contentId: "",
  triggerRef: { current: null },
});

export function TooltipProvider({ children }: { children: ReactNode }) {
  return <>{children}</>;
}

export function Tooltip({ children }: { children: ReactNode }) {
  const [open, setOpen] = useState(false);
  const contentId = useId();
  const triggerRef = useRef<HTMLElement | null>(null);
  const closeTimerRef = useRef<number | null>(null);

  const cancelClose = useCallback(() => {
    if (closeTimerRef.current !== null) {
      window.clearTimeout(closeTimerRef.current);
      closeTimerRef.current = null;
    }
  }, []);

  const openTooltip = useCallback(() => {
    cancelClose();
    setOpen(true);
  }, [cancelClose]);

  const closeTooltip = useCallback(() => {
    cancelClose();
    setOpen(false);
  }, [cancelClose]);

  const scheduleClose = useCallback(() => {
    cancelClose();
    closeTimerRef.current = window.setTimeout(() => {
      closeTimerRef.current = null;
      setOpen(false);
    }, CLOSE_DELAY_MS);
  }, [cancelClose]);

  useEffect(() => cancelClose, [cancelClose]);

  return (
    <TooltipContext.Provider
      value={{ open, openTooltip, closeTooltip, scheduleClose, cancelClose, contentId, triggerRef }}
    >
      <span className="inline-flex" ref={triggerRef}>{children}</span>
    </TooltipContext.Provider>
  );
}

export function TooltipTrigger({ children, asChild }: { children: ReactElement; asChild?: boolean }) {
  const { closeTooltip, contentId, open, openTooltip, scheduleClose } = useContext(TooltipContext);
  const child = Children.only(children);
  if (!isValidElement(child)) return null;
  const childProps = child.props as {
    onBlur?: (event: React.FocusEvent<HTMLElement>) => void;
    onFocus?: (event: React.FocusEvent<HTMLElement>) => void;
    onMouseEnter?: (event: React.MouseEvent<HTMLElement>) => void;
    onMouseLeave?: (event: React.MouseEvent<HTMLElement>) => void;
    onKeyDown?: (event: React.KeyboardEvent<HTMLElement>) => void;
  };

  const handlers = {
    "aria-describedby": open ? contentId : undefined,
    onBlur: (event: React.FocusEvent<HTMLElement>) => {
      childProps.onBlur?.(event);
      closeTooltip();
    },
    onFocus: (event: React.FocusEvent<HTMLElement>) => {
      childProps.onFocus?.(event);
      openTooltip();
    },
    onMouseEnter: (event: React.MouseEvent<HTMLElement>) => {
      childProps.onMouseEnter?.(event);
      openTooltip();
    },
    onMouseLeave: (event: React.MouseEvent<HTMLElement>) => {
      childProps.onMouseLeave?.(event);
      scheduleClose();
    },
    onKeyDown: (event: React.KeyboardEvent<HTMLElement>) => {
      childProps.onKeyDown?.(event);
      if (open && event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        closeTooltip();
      }
    },
  };

  if (asChild) return cloneElement(child, handlers);
  return <button type="button" {...handlers}>{child}</button>;
}

export function TooltipContent({
  className,
  children,
  onMouseEnter,
  onMouseLeave,
  style,
  ...props
}: HTMLAttributes<HTMLSpanElement>) {
  const { cancelClose, contentId, open, scheduleClose, triggerRef } = useContext(TooltipContext);
  const contentRef = useRef<HTMLSpanElement | null>(null);
  const [position, setPosition] = useState<{ top: number; left: number } | null>(null);

  useLayoutEffect(() => {
    if (!open) {
      setPosition((prev) => (prev === null ? prev : null));
      return;
    }

    const updatePosition = () => {
      const trigger = triggerRef.current;
      const content = contentRef.current;
      if (!trigger || !content) return;

      const rect = trigger.getBoundingClientRect();
      const { width: contentWidth, height: contentHeight } = content.getBoundingClientRect();

      let top = rect.bottom + TOOLTIP_OFFSET;
      if (top + contentHeight > window.innerHeight - VIEWPORT_PADDING) {
        top = Math.max(VIEWPORT_PADDING, rect.top - contentHeight - TOOLTIP_OFFSET);
      }

      const maxLeft = Math.max(VIEWPORT_PADDING, window.innerWidth - contentWidth - VIEWPORT_PADDING);
      const left = Math.min(
        Math.max(rect.left + rect.width / 2 - contentWidth / 2, VIEWPORT_PADDING),
        maxLeft,
      );

      setPosition((prev) => (prev && prev.top === top && prev.left === left ? prev : { top, left }));
    };

    updatePosition();
    window.addEventListener("scroll", updatePosition, true);
    window.addEventListener("resize", updatePosition, true);
    return () => {
      window.removeEventListener("scroll", updatePosition, true);
      window.removeEventListener("resize", updatePosition, true);
    };
  }, [open, triggerRef, children]);

  if (!open || typeof document === "undefined") return null;

  return createPortal(
    <span
      className={cn(
        "z-[70] w-max max-w-xs vc-corner-smooth rounded-[var(--vc-radius-8)] bg-[var(--vc-surface-active)] px-2.5 py-1.5 text-style-caption text-[var(--vc-text-primary)] shadow-[0_8px_24px_rgba(0,0,0,0.45)]",
        className,
      )}
      id={contentId}
      onMouseEnter={(event) => {
        onMouseEnter?.(event);
        cancelClose();
      }}
      onMouseLeave={(event) => {
        onMouseLeave?.(event);
        scheduleClose();
      }}
      ref={contentRef}
      role="tooltip"
      style={{
        ...style,
        position: "fixed",
        top: position?.top ?? 0,
        left: position?.left ?? 0,
        visibility: position ? style?.visibility : "hidden",
      }}
      {...props}
    >
      {children}
    </span>,
    document.body,
  );
}
