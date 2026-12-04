// SPDX-License-Identifier: AGPL-3.0-only
import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { formatAge, formatBytes } from "@/lib/format";
import { MetricChart, segments } from "./metric-chart";

const minute = 60_000;
const now = new Date("2026-11-30T12:00:00Z").getTime();

describe("metric chart", () => {
  it("breaks the line where the node was silent", () => {
    const at = [0, 5, 10, 60, 65].map((m) => ({ at: now - 70 * minute + m * minute, value: 1 }));
    expect(segments(at).map((s) => s.length)).toEqual([3, 2]);
    expect(segments([])).toEqual([]);
  });

  it("names the latest value and reads points from the keyboard", () => {
    const points = [
      { at: now - 10 * minute, value: 20 },
      { at: now - 5 * minute, value: 40 },
    ];
    render(<MetricChart title="CPU" points={points} max={100} format={(v) => `${v}%`} now={now} />);
    const chart = screen.getByRole("img", { name: "CPU over the last 24 hours, latest 40%" });
    fireEvent.keyDown(chart, { key: "ArrowLeft" });
    fireEvent.keyDown(chart, { key: "ArrowLeft" });
    expect(screen.getByRole("status").textContent).toContain("20%");
  });

  it("says when there is nothing to show", () => {
    render(<MetricChart title="Disk used" points={[]} max={0} format={String} now={now} />);
    expect(screen.getByText("no data")).toBeDefined();
  });

  it("formats sizes and ages", () => {
    expect(formatBytes(3_440_640)).toBe("3.3 MB");
    expect(formatBytes(512 * 1024 * 1024)).toBe("512 MB");
    expect(formatBytes(0)).toBe("0 B");
    expect(formatAge(null)).toBe("never");
    expect(formatAge(new Date(now - 4 * minute).toISOString(), now)).toBe("4 min ago");
  });
});
