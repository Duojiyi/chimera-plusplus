// Adapted from farion1231/cc-switch 8b2f3432, 0ed12410, 69e4995d (MIT)
import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  UsageDateRangePicker,
  exceedsMaxCustomRange,
} from "@/components/usage/UsageDateRangePicker";

function toTs(d: Date): number {
  return Math.floor(d.getTime() / 1000);
}

function openPicker(
  onApply = vi.fn(),
  options: {
    selection?: Parameters<typeof UsageDateRangePicker>[0]["selection"];
    minDate?: string | null;
  } = {},
) {
  render(
    <UsageDateRangePicker
      selection={options.selection ?? { preset: "7d" }}
      onApply={onApply}
      triggerLabel="7d"
      minDate={options.minDate}
    />,
  );
  fireEvent.click(screen.getByRole("button", { name: /7d/ }));
  return onApply;
}

describe("UsageDateRangePicker bounds", () => {
  it("clamps a start date typed before minDate (prevents 1905 / 44k-bar freeze)", () => {
    const onApply = openPicker(vi.fn(), { minDate: "2025-06-01" });
    const [startInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    expect(startInput.min).toBe("2025-06-01");
    fireEvent.change(startInput, { target: { value: "1905-11-18" } });
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

    expect(onApply).toHaveBeenCalledTimes(1);
    const applied = onApply.mock.calls[0][0];
    expect(applied.preset).toBe("custom");
    expect(applied.customStartDate).toBe(toTs(new Date(2025, 5, 1, 0, 0, 0)));
    expect(applied.customEndDate).toBe(toTs(new Date(2025, 5, 1, 23, 59, 59)));
  });

  it("clamps a 1905 start date to the default 2020-01-01 floor when minDate is omitted", () => {
    const onApply = openPicker();
    const [startInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    expect(startInput.min).toBe("2020-01-01");
    fireEvent.change(startInput, { target: { value: "1905-11-18" } });
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

    expect(onApply).toHaveBeenCalledTimes(1);
    expect(onApply.mock.calls[0][0].customStartDate).toBe(
      toTs(new Date(2020, 0, 1, 0, 0, 0)),
    );
  });

  it("keeps a year being typed digit by digit without corrupting it to 1902", () => {
    const onApply = openPicker(vi.fn(), { minDate: "2025-06-01" });
    const [startInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    for (const value of [
      "0002-11-18",
      "0020-11-18",
      "0202-11-18",
      "2025-11-18",
    ]) {
      fireEvent.change(startInput, { target: { value } });
      expect(startInput.value).toBe(value);
    }
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

    const applied = new Date(onApply.mock.calls[0][0].customStartDate * 1000);
    expect([
      applied.getFullYear(),
      applied.getMonth(),
      applied.getDate(),
    ]).toEqual([2025, 10, 18]);
  });

  it("drops an unfinished year on blur without changing the start date", () => {
    const onApply = openPicker(vi.fn(), { minDate: "2025-06-01" });
    const [startInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    const original = startInput.value;
    fireEvent.focus(startInput);
    fireEvent.change(startInput, { target: { value: "0002-11-18" } });
    expect(startInput.value).toBe("0002-11-18");
    fireEvent.blur(startInput);
    expect(startInput.value).toBe(original);

    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));
    const applied = new Date(onApply.mock.calls[0][0].customStartDate * 1000);
    expect(applied.getFullYear()).toBe(Number(original.slice(0, 4)));
  });

  it("clamps an end date typed after today to local 23:59:59", () => {
    const onApply = openPicker(vi.fn(), { minDate: "2025-06-01" });
    const [, endInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    fireEvent.change(endInput, { target: { value: "9999-12-31" } });
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

    const now = new Date();
    const endOfToday = toTs(
      new Date(now.getFullYear(), now.getMonth(), now.getDate(), 23, 59, 59),
    );
    expect(onApply.mock.calls[0][0].customEndDate).toBe(endOfToday);
  });

  it("disables calendar days after today and before minDate", () => {
    const now = new Date();
    const todayStart = toTs(
      new Date(now.getFullYear(), now.getMonth(), now.getDate()),
    );
    render(
      <UsageDateRangePicker
        selection={{
          preset: "custom",
          customStartDate: todayStart,
          customEndDate: toTs(now),
        }}
        onApply={vi.fn()}
        triggerLabel="custom"
        minDate="2020-01-01"
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: /custom/ }));
    const days = Array.from(
      document.querySelectorAll<HTMLButtonElement>("button[aria-pressed]"),
    ).filter((btn) => /^\d+$/.test(btn.textContent ?? ""));
    expect(days).toHaveLength(42);
    const todayBtn = days.find(
      (btn) => btn.getAttribute("aria-current") === "date",
    );
    expect(todayBtn).toBeDefined();
    expect(todayBtn).not.toBeDisabled();
    const todayIndex = days.indexOf(todayBtn!);
    days.forEach((btn, index) => {
      if (index > todayIndex) expect(btn).toBeDisabled();
      else expect(btn).not.toBeDisabled();
    });
  });
});

describe("UsageDateRangePicker full-day selection", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date(2026, 5, 22, 11, 23, 45));
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  function renderOpen(
    selection: Parameters<typeof UsageDateRangePicker>[0]["selection"],
    onApply = vi.fn(),
  ) {
    render(
      <UsageDateRangePicker
        selection={selection}
        onApply={onApply}
        triggerLabel="range"
        minDate="2025-06-01"
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: /range/ }));
    return onApply;
  }

  function clickJuneDay(day: number) {
    const button = Array.from(
      document.querySelectorAll<HTMLButtonElement>("button[aria-pressed]"),
    ).find((btn) => btn.textContent === String(day) && !btn.disabled);
    expect(button).toBeDefined();
    fireEvent.click(button!);
  }

  it("uses the full local day (00:00:00..23:59:59) when a single calendar date is selected", () => {
    const onApply = renderOpen({ preset: "1d" });
    clickJuneDay(1);
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

    expect(onApply).toHaveBeenCalledWith({
      preset: "custom",
      customStartDate: toTs(new Date(2026, 5, 1, 0, 0, 0)),
      customEndDate: toTs(new Date(2026, 5, 1, 23, 59, 59)),
      liveEndTime: false,
    });
  });

  it("defaults an edited end date to local 23:59:59", () => {
    const start = toTs(new Date(2026, 5, 1, 0, 0, 0));
    const onApply = renderOpen({
      preset: "custom",
      customStartDate: start,
      customEndDate: toTs(new Date(2026, 5, 1, 23, 59, 59)),
    });
    const [, endInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    fireEvent.change(endInput, { target: { value: "2026-06-03" } });
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

    expect(onApply).toHaveBeenCalledWith({
      preset: "custom",
      customStartDate: start,
      customEndDate: toTs(new Date(2026, 5, 3, 23, 59, 59)),
      liveEndTime: false,
    });
  });

  it("preserves a drafted end date when refining the start date", () => {
    const onApply = renderOpen({ preset: "1d" });
    clickJuneDay(1);
    clickJuneDay(3);
    const [startInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    fireEvent.focus(startInput);
    clickJuneDay(2);
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

    expect(onApply).toHaveBeenCalledWith({
      preset: "custom",
      customStartDate: toTs(new Date(2026, 5, 2, 0, 0, 0)),
      customEndDate: toTs(new Date(2026, 5, 3, 23, 59, 59)),
      liveEndTime: false,
    });
  });

  it("treats an end date picked before the start as a new single full day", () => {
    const onApply = renderOpen({
      preset: "custom",
      customStartDate: toTs(new Date(2026, 5, 10, 0, 0, 0)),
      customEndDate: toTs(new Date(2026, 5, 12, 23, 59, 59)),
    });
    const [, endInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    fireEvent.focus(endInput);
    clickJuneDay(5);
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

    expect(onApply).toHaveBeenCalledWith({
      preset: "custom",
      customStartDate: toTs(new Date(2026, 5, 5, 0, 0, 0)),
      customEndDate: toTs(new Date(2026, 5, 5, 23, 59, 59)),
      liveEndTime: false,
    });
  });

  it("rejects empty or incomplete date text on confirm instead of applying stale draft dates", () => {
    const onApply = renderOpen({
      preset: "custom",
      customStartDate: toTs(new Date(2026, 5, 10, 0, 0, 0)),
      customEndDate: toTs(new Date(2026, 5, 12, 23, 59, 59)),
    });
    const [startInput, endInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');

    fireEvent.change(startInput, { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));
    expect(onApply).not.toHaveBeenCalled();
    expect(screen.getByText("请选择完整的开始/结束时间")).toBeInTheDocument();

    fireEvent.change(startInput, { target: { value: "0002-11-18" } });
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));
    expect(onApply).not.toHaveBeenCalled();
    expect(screen.getByText("请选择完整的开始/结束时间")).toBeInTheDocument();

    fireEvent.change(startInput, { target: { value: "2026-06-10" } });
    fireEvent.change(endInput, { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));
    expect(onApply).not.toHaveBeenCalled();
    expect(screen.getByText("请选择完整的开始/结束时间")).toBeInTheDocument();
  });

  it("enforces the 30-day maximum custom range and allows inclusive 30-day spans", () => {
    const onApply = renderOpen({
      preset: "custom",
      customStartDate: toTs(new Date(2026, 4, 1, 0, 0, 0)),
      customEndDate: toTs(new Date(2026, 5, 15, 23, 59, 59)),
    });

    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));
    expect(onApply).not.toHaveBeenCalled();
    expect(screen.getByText("时间范围过大，请缩小范围")).toBeInTheDocument();

    // 2026-05-24 00:00:00 .. 2026-06-22 23:59:59 is exactly 30 inclusive days (29*86400 + 86399 <= 30*86400).
    const [startInput, endInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    fireEvent.change(startInput, { target: { value: "2026-05-24" } });
    fireEvent.change(endInput, { target: { value: "2026-06-22" } });
    fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

    expect(onApply).toHaveBeenCalledTimes(1);
    expect(onApply).toHaveBeenCalledWith({
      preset: "custom",
      customStartDate: toTs(new Date(2026, 4, 24, 0, 0, 0)),
      customEndDate: toTs(new Date(2026, 5, 22, 23, 59, 59)),
      liveEndTime: false,
    });
  });

  it("prevents Confirm mousedown from blurring date inputs on WebKit/macOS before handleApply runs (R2B-07)", () => {
    const onApply = renderOpen({
      preset: "custom",
      customStartDate: toTs(new Date(2026, 5, 10, 0, 0, 0)),
      customEndDate: toTs(new Date(2026, 5, 12, 23, 59, 59)),
    });
    const [startInput] =
      document.querySelectorAll<HTMLInputElement>('input[type="date"]');
    const confirmBtn = screen.getByRole("button", { name: "common.confirm" });

    fireEvent.focus(startInput);
    fireEvent.change(startInput, { target: { value: "0002-11-18" } });

    // On WKWebView, mouseDown must preventDefault() so the input does not blur with relatedTarget === null.
    const mouseDownEvent = new MouseEvent("mousedown", {
      bubbles: true,
      cancelable: true,
    });
    confirmBtn.dispatchEvent(mouseDownEvent);
    expect(mouseDownEvent.defaultPrevented).toBe(true);

    fireEvent.click(confirmBtn);
    expect(onApply).not.toHaveBeenCalled();
    expect(screen.getByText("请选择完整的开始/结束时间")).toBeInTheDocument();
  });

  it("allows an inclusive 30-day range spanning a 25-hour fall-back DST day while rejecting 31 days (R2B-07)", () => {
    // Simulate EDT (UTC-4, offset 240) -> EST (UTC-5, offset 300) fall-back on 2026-11-01.
    const dstCutoffMs = Date.UTC(2026, 10, 1, 6, 0, 0);
    const offsetSpy = vi
      .spyOn(Date.prototype, "getTimezoneOffset")
      .mockImplementation(function (this: Date) {
        return this.getTime() < dstCutoffMs ? 240 : 300;
      });
    try {
      // 2026-10-15 00:00:00 EDT .. 2026-11-13 23:59:59 EST = 29*86400 + 86399 + 3600 = 2,595,599s
      const dstStart = Math.floor(Date.UTC(2026, 9, 15, 4, 0, 0) / 1000);
      const dstEnd30 = Math.floor(Date.UTC(2026, 10, 14, 4, 59, 59) / 1000);
      expect(dstEnd30 - dstStart).toBe(30 * 86400 + 3599);
      expect(exceedsMaxCustomRange(dstStart, dstEnd30)).toBe(false);

      // 31 inclusive calendar days across DST is still rejected.
      const dstEnd31 = dstEnd30 + 86400;
      expect(exceedsMaxCustomRange(dstStart, dstEnd31)).toBe(true);

      // Non-DST 30 days + 1s (31 calendar days) is still rejected.
      const nonDstStart = toTs(new Date(2026, 4, 23, 0, 0, 0));
      const nonDstOver = nonDstStart + 30 * 86400 + 1;
      expect(exceedsMaxCustomRange(nonDstStart, nonDstOver)).toBe(true);

      // End-to-end confirm inside the picker with a DST fall-back 30-day custom range.
      vi.setSystemTime(new Date(Date.UTC(2026, 10, 15, 12, 0, 0)));
      const onApply = renderOpen({
        preset: "custom",
        customStartDate: dstStart,
        customEndDate: dstEnd30,
      });
      fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));
      expect(onApply).toHaveBeenCalledTimes(1);
      expect(onApply).toHaveBeenCalledWith({
        preset: "custom",
        customStartDate: dstStart,
        customEndDate: dstEnd30,
        liveEndTime: false,
      });
    } finally {
      offsetSpy.mockRestore();
    }
  });
});
