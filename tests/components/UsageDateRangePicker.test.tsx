// Adapted from farion1231/cc-switch 8b2f3432, 0ed12410, 69e4995d (MIT)
import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { UsageDateRangePicker } from "@/components/usage/UsageDateRangePicker";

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
});
