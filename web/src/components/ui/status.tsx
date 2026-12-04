// SPDX-License-Identifier: AGPL-3.0-only
import { cn } from "@/lib/utils";

const tones = {
  good: "bg-good",
  warning: "bg-warning",
  bad: "bg-destructive",
  off: "bg-muted-foreground",
} as const;

/** A coloured dot with its meaning in words, so colour is never the only signal. */
export function Status({ tone, children }: { tone: keyof typeof tones; children: React.ReactNode }) {
  return (
    <span className="inline-flex items-center gap-1.5 text-sm">
      <span aria-hidden="true" className={cn("size-2 rounded-full", tones[tone])} />
      {children}
    </span>
  );
}
