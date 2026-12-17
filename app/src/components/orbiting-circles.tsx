import { cn } from "@/lib/utils";

type OrbitingCirclesProps = {
  /** Diameter in pixels. */
  size?: number;
  /** Announces the ongoing operation to assistive technology when supplied. */
  label?: string;
  tone?: "neutral" | "aqua";
  className?: string;
};

/** A small, calm progress indicator for operations whose duration is unknown. */
export function OrbitingCircles({
  size = 48,
  label,
  tone = "neutral",
  className,
}: OrbitingCirclesProps) {
  const centerSize = size * 0.25;
  const orbitSize = size / 6;
  const centerToneClass = tone === "aqua" ? "bg-[var(--vc-color-aqua)]" : "bg-[var(--vc-text-primary)]";
  const orbitToneClass = tone === "aqua" ? "bg-[var(--vc-color-aqua)]/70" : "bg-[var(--vc-text-secondary)]";

  return (
    <div
      aria-hidden={label ? undefined : true}
      aria-label={label}
      role={label ? "status" : undefined}
      className={cn("relative flex shrink-0 items-center justify-center", className)}
      style={{ width: size, height: size }}
    >
      {label && <span className="sr-only">{label}</span>}
      <div
        className={cn("rounded-full", centerToneClass)}
        style={{ width: centerSize, height: centerSize }}
      />
      {(["vc-orbit-cw", "vc-orbit-ccw"] as const).map((orbitClass) => (
        <div key={orbitClass} className={cn("absolute inset-0", orbitClass)}>
          <div
            className={cn("absolute top-0 left-1/2 rounded-full", orbitToneClass)}
            style={{
              width: orbitSize,
              height: orbitSize,
              marginLeft: -orbitSize / 2,
            }}
          />
        </div>
      ))}
    </div>
  );
}
