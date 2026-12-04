// SPDX-License-Identifier: AGPL-3.0-only
import { useEffect, useRef, useState } from "react";
import { formatTime } from "@/lib/format";

export interface Point {
  at: number;
  value: number;
}

const HEIGHT = 140;
const PAD = { top: 8, right: 8, bottom: 20, left: 56 };
const DAY = 24 * 3600 * 1000;
/** Samples are five minutes apart; a longer silence is a gap, not a slope. */
const GAP = 11 * 60 * 1000;

/** Splits the series where the node was silent, so the line does not bridge an outage. */
export function segments(points: Point[]): Point[][] {
  const out: Point[][] = [];
  for (const p of points) {
    const last = out.at(-1)?.at(-1);
    if (!last || p.at - last.at > GAP) out.push([p]);
    else out.at(-1)!.push(p);
  }
  return out;
}

function useWidth() {
  const ref = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(600);
  useEffect(() => {
    const element = ref.current;
    if (!element || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(([entry]) => {
      if (entry) setWidth(Math.max(200, entry.contentRect.width));
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  return [ref, width] as const;
}

/** One measure over the last 24 hours. The title names it, so there is no legend. */
export function MetricChart({ title, points, max, format, now = Date.now() }: {
  title: string;
  points: Point[];
  max: number;
  format: (value: number) => string;
  now?: number;
}) {
  const [ref, width] = useWidth();
  const [active, setActive] = useState<number | null>(null);
  const start = now - DAY;
  const top = max > 0 ? max : 1;
  const x = (at: number) => PAD.left + ((at - start) / DAY) * (width - PAD.left - PAD.right);
  const y = (value: number) => PAD.top + (1 - Math.min(value, top) / top) * (HEIGHT - PAD.top - PAD.bottom);
  const baseline = y(0);
  const latest = points.at(-1);
  const hovered = active === null ? undefined : points[active];

  const nearest = (clientX: number, left: number) => {
    const at = start + ((clientX - left - PAD.left) / (width - PAD.left - PAD.right)) * DAY;
    let best: number | null = null;
    let distance = Infinity;
    points.forEach((p, i) => {
      if (Math.abs(p.at - at) < distance) [best, distance] = [i, Math.abs(p.at - at)];
    });
    return best;
  };

  return (
    <figure className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-1">
      <figcaption className="flex items-baseline justify-between gap-2">
        <span className="text-sm font-medium">{title}</span>
        <span className="text-sm text-muted-foreground tabular-nums">{latest ? format(latest.value) : "no data"}</span>
      </figcaption>
      {/* The SVG is positioned out of flow so that it never holds its own container open. */}
      <div ref={ref} className="relative min-w-0" style={{ height: HEIGHT }}>
        <svg
          width={width}
          height={HEIGHT}
          role="img"
          aria-label={`${title} over the last 24 hours${latest ? `, latest ${format(latest.value)}` : ", no data"}`}
          tabIndex={0}
          className="absolute top-0 left-0 block touch-none focus-visible:outline-2 focus-visible:outline-ring"
          onPointerMove={(e) => setActive(nearest(e.clientX, e.currentTarget.getBoundingClientRect().left))}
          onPointerLeave={() => setActive(null)}
          onBlur={() => setActive(null)}
          onKeyDown={(e) => {
            if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
            e.preventDefault();
            const step = e.key === "ArrowLeft" ? -1 : 1;
            setActive((i) => Math.min(points.length - 1, Math.max(0, i === null ? points.length - 1 : i + step)));
          }}
        >
          {[0.5, 1].map((fraction) => (
            <g key={fraction}>
              <line x1={PAD.left} x2={width - PAD.right} y1={y(top * fraction)} y2={y(top * fraction)} className="stroke-chart-grid" />
              <text x={PAD.left - 8} y={y(top * fraction) + 4} textAnchor="end" className="fill-muted-foreground text-xs tabular-nums">
                {format(top * fraction)}
              </text>
            </g>
          ))}
          <line x1={PAD.left} x2={width - PAD.right} y1={baseline} y2={baseline} className="stroke-chart-axis" />
          {["24 h ago", "12 h ago", "now"].map((label, i) => (
            <text key={label} x={x(start + (i * DAY) / 2)} y={HEIGHT - 4} textAnchor={(["start", "middle", "end"] as const)[i]} className="fill-muted-foreground text-xs">
              {label}
            </text>
          ))}
          {segments(points).map((segment) => {
            const line = segment.map((p) => `${x(p.at)},${y(p.value)}`).join(" L");
            const first = segment[0]!;
            const last = segment.at(-1)!;
            return (
              <g key={first.at}>
                <path d={`M${x(first.at)},${baseline} L${line} L${x(last.at)},${baseline} Z`} className="fill-chart-series opacity-10" />
                {segment.length > 1 ? (
                  <path d={`M${line}`} fill="none" strokeWidth={2} strokeLinejoin="round" strokeLinecap="round" className="stroke-chart-series" />
                ) : (
                  <circle cx={x(first.at)} cy={y(first.value)} r={4} className="fill-chart-series" />
                )}
              </g>
            );
          })}
          {hovered ? (
            <g>
              <line x1={x(hovered.at)} x2={x(hovered.at)} y1={PAD.top} y2={baseline} className="stroke-chart-axis" />
              <circle cx={x(hovered.at)} cy={y(hovered.value)} r={4} strokeWidth={2} className="fill-chart-series stroke-card" />
            </g>
          ) : null}
        </svg>
        {hovered ? (
          <div
            role="status"
            className="pointer-events-none absolute top-0 rounded-md border border-border bg-card px-2 py-1 text-xs shadow-sm"
            style={x(hovered.at) > width / 2 ? { right: width - x(hovered.at) + 8 } : { left: x(hovered.at) + 8 }}
          >
            <strong className="tabular-nums">{format(hovered.value)}</strong> <span className="text-muted-foreground">at {formatTime(hovered.at)}</span>
          </div>
        ) : null}
      </div>
    </figure>
  );
}
