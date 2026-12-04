// SPDX-License-Identifier: AGPL-3.0-only

const UNITS = ["B", "KB", "MB", "GB", "TB"];

/** Binary multiples, one decimal below 100: `1.5 GB`, `512 MB`. */
export function formatBytes(bytes: number): string {
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < UNITS.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = unit === 0 || value >= 100 ? 0 : 1;
  return `${Number(value.toFixed(digits))} ${UNITS[unit]}`;
}

export const formatPercent = (value: number) => `${Math.round(value)}%`;

export const share = (used: number, total: number) => (total > 0 ? (used / total) * 100 : 0);

/** How long ago, coarsely: `just now`, `4 min ago`, `3 h ago`, `2 d ago`. */
export function formatAge(iso: string | null | undefined, now = Date.now()): string {
  if (!iso) return "never";
  const seconds = Math.max(0, (now - new Date(iso).getTime()) / 1000);
  if (seconds < 60) return "just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)} min ago`;
  if (seconds < 86_400) return `${Math.floor(seconds / 3600)} h ago`;
  return `${Math.floor(seconds / 86_400)} d ago`;
}

export const formatTime = (ms: number) => new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
