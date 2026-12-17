import type { HTMLAttributes, ReactNode } from "react";

import { Icon } from "@/design-system/icons";
import { cn } from "@/lib/utils";

export type ToastProps = HTMLAttributes<HTMLDivElement> & {
  variant?: "success" | "danger";
  children: ReactNode;
};

export function Toast({ className, children, variant = "success", ...props }: ToastProps) {
  const success = variant === "success";
  return (
    <div
      className={cn(
        "vc-corner-smooth flex min-h-12 w-fit max-w-[min(560px,calc(100vw-3rem))] items-center gap-[var(--vc-gap-8)] rounded-[var(--vc-radius-16)] px-[var(--vc-gap-24)] py-3",
        success
          ? "bg-[var(--vc-success-foreground)] text-[var(--vc-success)]"
          : "bg-[var(--vc-danger-foreground)] text-[var(--vc-text-primary)]",
        className,
      )}
      role={success ? "status" : "alert"}
      {...props}
    >
      <Icon
        aria-hidden
        className={cn("size-6 shrink-0", success ? "text-[var(--vc-success)]" : "text-[var(--vc-danger)]")}
        name={success ? "check24" : "x24"}
      />
      <span
        className="text-style-body min-w-0 break-words font-medium tracking-[-0.02em]"
        style={{ lineHeight: "var(--vc-leading-caption)" }}
      >
        {children}
      </span>
    </div>
  );
}
