import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  CalendarDays,
  ChevronDown,
  ChevronLeft,
  ChevronRight,
} from "lucide-react";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "@/components/ui/popover";
import { cn } from "@/lib/utils";
import { getUsageRangePresetLabel, resolveUsageRange } from "@/lib/usageRange";
import { getLocaleFromLanguage } from "./format";
import type { UsageRangePreset, UsageRangeSelection } from "@/types/usage";

type DraftField = "start" | "end";

// Adapted from farion1231/cc-switch 8b2f3432, 0ed12410, 69e4995d (MIT)
const PRESETS: UsageRangePreset[] = ["today", "1d", "7d", "14d", "30d"];
const DEFAULT_MIN_USAGE_DATE = "2020-01-01";
const MAX_CUSTOM_RANGE_SECONDS = 30 * 86400;
const MAX_CUSTOM_RANGE_DAYS = 30;

interface UsageDateRangePickerProps {
  selection: UsageRangeSelection;
  onApply: (selection: UsageRangeSelection) => void;
  triggerLabel: string;
  /** Optional earliest selectable local date (`YYYY-MM-DD`). Defaults to `2020-01-01` to prevent huge chart ranges. */
  minDate?: string | null;
}

/* ── helpers ── */

function startOfDay(d: Date): Date {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate());
}

function endOfDay(d: Date): Date {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate(), 23, 59, 59);
}

function isSameDay(a: Date, b: Date): boolean {
  return (
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate()
  );
}

function toTs(d: Date): number {
  return Math.floor(d.getTime() / 1000);
}

function fromTs(ts: number): Date {
  return new Date(ts * 1000);
}

/**
 * Returns true when `[startTs, endTs]` exceeds the 30-day custom range limit.
 * Accounts for fall-back DST transitions (25-hour local days) and inclusive
 * 30-calendar-day spans so `resolveUsageRange({ preset: "30d" })` and 30-day
 * calendar ranges are never rejected during fall-back DST windows.
 */
export function exceedsMaxCustomRange(startTs: number, endTs: number): boolean {
  const startDate = fromTs(startTs);
  const endDate = fromTs(endTs);
  const dstFallBackSeconds = Math.max(
    0,
    (endDate.getTimezoneOffset() - startDate.getTimezoneOffset()) * 60,
  );
  if (endTs - startTs <= MAX_CUSTOM_RANGE_SECONDS + dstFallBackSeconds) {
    return false;
  }
  const startUtcDay = Date.UTC(
    startDate.getFullYear(),
    startDate.getMonth(),
    startDate.getDate(),
  );
  const endUtcDay = Date.UTC(
    endDate.getFullYear(),
    endDate.getMonth(),
    endDate.getDate(),
  );
  const inclusiveDays = Math.round((endUtcDay - startUtcDay) / 86400000) + 1;
  return inclusiveDays > MAX_CUSTOM_RANGE_DAYS;
}

function fmtDate(ts: number): string {
  const d = fromTs(ts);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

function fmtTime(ts: number): string {
  const d = fromTs(ts);
  return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
}

/** Start resolves to 00:00:00 and end resolves to 23:59:59 in local time so picking a date selects the full day. */
function getDayBoundaryTs(day: Date, field: DraftField): number {
  return toTs(field === "start" ? startOfDay(day) : endOfDay(day));
}

/**
 * Parse a date input (`YYYY-MM-DD`) into a local day-boundary timestamp, or `null` when incomplete/invalid.
 * Reject years < 1000 so digit-by-digit typing (`0002-11-18`) is not interpreted as 1902 by `new Date`.
 */
function parseDateInput(value: string, field: DraftField): number | null {
  const match = /^(\d{4,})-(\d{2})-(\d{2})$/.exec(value);
  if (!match) return null;
  const y = Number(match[1]);
  const m = Number(match[2]);
  const d = Number(match[3]);
  if (y < 1000) return null;
  const date = new Date(y, m - 1, d);
  if (date.getMonth() !== m - 1 || date.getDate() !== d) return null;
  return getDayBoundaryTs(date, field);
}

function parseLocalDayStart(value: string | null | undefined): number | null {
  const match = value ? /^(\d{4})-(\d{2})-(\d{2})$/.exec(value) : null;
  if (!match) return null;
  const y = Number(match[1]);
  const m = Number(match[2]);
  const d = Number(match[3]);
  const date = new Date(y, m - 1, d);
  if (date.getMonth() !== m - 1 || date.getDate() !== d) return null;
  return toTs(date);
}

function endOfTodayTs(): number {
  return toTs(endOfDay(new Date()));
}

function parseTimeInput(ts: number, value: string): number {
  const [h, min] = value.split(":").map(Number);
  if (!Number.isFinite(h) || !Number.isFinite(min)) return ts;
  const base = fromTs(ts);
  return toTs(
    new Date(base.getFullYear(), base.getMonth(), base.getDate(), h, min),
  );
}

function setDateKeepTime(ts: number, day: Date): number {
  const base = fromTs(ts);
  return toTs(
    new Date(
      day.getFullYear(),
      day.getMonth(),
      day.getDate(),
      base.getHours(),
      base.getMinutes(),
    ),
  );
}

function getCalendarDays(month: Date): Date[] {
  const first = new Date(month.getFullYear(), month.getMonth(), 1);
  const gridStart = new Date(first);
  gridStart.setDate(first.getDate() - first.getDay());
  return Array.from({ length: 42 }, (_, i) => {
    const d = new Date(gridStart);
    d.setDate(gridStart.getDate() + i);
    return d;
  });
}

/* ── component ── */

export function UsageDateRangePicker({
  selection,
  onApply,
  triggerLabel,
  minDate,
}: UsageDateRangePickerProps) {
  const { t, i18n } = useTranslation();
  const [open, setOpen] = useState(false);
  const [activeField, setActiveField] = useState<DraftField>("start");
  const resolvedRange = useMemo(
    () => resolveUsageRange(selection),
    [selection],
  );
  const [draftStart, setDraftStart] = useState(resolvedRange.startDate);
  const [draftEnd, setDraftEnd] = useState(resolvedRange.endDate);
  const [draftLiveEnd, setDraftLiveEnd] = useState(
    selection.preset === "custom" ? (selection.liveEndTime ?? false) : false,
  );
  // Before any date edit in the popover, picking a start date selects that full single day (00:00:00..23:59:59).
  const [hasEditedCustomDraft, setHasEditedCustomDraft] = useState(
    selection.preset === "custom",
  );
  const [displayMonth, setDisplayMonth] = useState(
    () =>
      new Date(
        fromTs(resolvedRange.startDate).getFullYear(),
        fromTs(resolvedRange.startDate).getMonth(),
        1,
      ),
  );
  const [error, setError] = useState<string | null>(null);
  // Raw date input text while typing unfinished years (e.g. `0002-11-18`); cleared on valid parse, calendar pick, or blur.
  const [dateText, setDateText] = useState<Record<DraftField, string | null>>({
    start: null,
    end: null,
  });
  const confirmButtonRef = useRef<HTMLButtonElement | null>(null);

  const minTs =
    parseLocalDayStart(minDate) ?? parseLocalDayStart(DEFAULT_MIN_USAGE_DATE)!;
  const maxTs = endOfTodayTs();
  const clampTs = (ts: number) => Math.min(Math.max(ts, minTs), maxTs);

  const language = i18n.resolvedLanguage || i18n.language || "en";
  const locale = getLocaleFromLanguage(language);

  // Reset draft when popover opens
  useEffect(() => {
    if (!open) return;
    const r = resolveUsageRange(selection);
    setDraftStart(r.startDate);
    setDraftEnd(r.endDate);
    setDraftLiveEnd(
      selection.preset === "custom" ? (selection.liveEndTime ?? false) : false,
    );
    setHasEditedCustomDraft(selection.preset === "custom");
    setDisplayMonth(
      new Date(
        fromTs(r.startDate).getFullYear(),
        fromTs(r.startDate).getMonth(),
        1,
      ),
    );
    setActiveField("start");
    setError(null);
    setDateText({ start: null, end: null });
  }, [open, selection]);

  // Keep draftEnd ticking when live mode is active and popover is open
  useEffect(() => {
    if (!open || !draftLiveEnd) return;
    const tick = () => setDraftEnd(Math.floor(Date.now() / 1000));
    tick();
    const id = setInterval(tick, 1000);
    return () => clearInterval(id);
  }, [open, draftLiveEnd]);

  const calendarDays = useMemo(
    () => getCalendarDays(displayMonth),
    [displayMonth],
  );

  const weekdayLabels = useMemo(
    () =>
      Array.from({ length: 7 }, (_, i) =>
        new Intl.DateTimeFormat(locale, { weekday: "narrow" }).format(
          new Date(2024, 0, 7 + i),
        ),
      ),
    [locale],
  );

  const startDay = fromTs(draftStart);
  const endDay = fromTs(draftEnd);
  const today = new Date();

  /* Pick a date from the calendar */
  const handleDatePick = (day: Date) => {
    setError(null);
    setDateText({ start: null, end: null });

    // When live end time is active, calendar only controls start date
    if (draftLiveEnd) {
      const nextTs = clampTs(setDateKeepTime(draftStart, day));
      setDraftStart(nextTs);
      return;
    }

    const nextTs = clampTs(getDayBoundaryTs(day, activeField));

    if (activeField === "start") {
      setDraftStart(nextTs);
      // First pick, existing single-day range, or start past end: snap end to 23:59:59 of that local day
      if (
        !hasEditedCustomDraft ||
        isSameDay(startDay, endDay) ||
        nextTs > draftEnd
      ) {
        setDraftEnd(clampTs(getDayBoundaryTs(day, "end")));
      }
      // Auto-advance to end field
      setActiveField("end");
    } else {
      // If picked end < start, treat as new single-day range and auto-advance
      if (nextTs < draftStart) {
        setDraftStart(clampTs(getDayBoundaryTs(day, "start")));
        setDraftEnd(nextTs);
        setActiveField("end");
      } else {
        setDraftEnd(nextTs);
      }
    }
    setHasEditedCustomDraft(true);

    // Navigate calendar if the day is outside the displayed month
    if (
      day.getMonth() !== displayMonth.getMonth() ||
      day.getFullYear() !== displayMonth.getFullYear()
    ) {
      setDisplayMonth(new Date(day.getFullYear(), day.getMonth(), 1));
    }
  };

  const handleApply = () => {
    setError(null);

    let resolvedStart = draftStart;
    if (dateText.start !== null) {
      const parsedStart = parseDateInput(dateText.start, "start");
      if (parsedStart == null) {
        setError(t("usage.invalidTimeRange", "请选择完整的开始/结束时间"));
        return;
      }
      resolvedStart = parsedStart;
    }

    let resolvedEnd = draftEnd;
    if (!draftLiveEnd && dateText.end !== null) {
      const parsedEnd = parseDateInput(dateText.end, "end");
      if (parsedEnd == null) {
        setError(t("usage.invalidTimeRange", "请选择完整的开始/结束时间"));
        return;
      }
      resolvedEnd = parsedEnd;
    }

    // Clamp typed dates on confirm so digit-by-digit year input is never interrupted mid-edit.
    const start = clampTs(resolvedStart);
    const end = draftLiveEnd
      ? resolvedEnd
      : resolvedEnd < minTs
        ? clampTs(getDayBoundaryTs(fromTs(minTs), "end"))
        : clampTs(resolvedEnd);
    if (start > end) {
      setError(t("usage.invalidTimeRangeOrder", "开始时间不能晚于结束时间"));
      return;
    }
    if (exceedsMaxCustomRange(start, end)) {
      setError(t("usage.timeRangeTooLarge", "时间范围过大，请缩小范围"));
      return;
    }
    onApply({
      preset: "custom",
      customStartDate: start,
      customEndDate: end,
      liveEndTime: draftLiveEnd,
    });
    setOpen(false);
  };

  const goToToday = () => {
    setDisplayMonth(new Date(today.getFullYear(), today.getMonth(), 1));
  };

  /* ── Field card (start / end) ── */
  const renderField = (field: DraftField) => {
    const isActive = activeField === field;
    const isEndLive = field === "end" && draftLiveEnd;
    const ts = field === "start" ? draftStart : draftEnd;
    const setTs = field === "start" ? setDraftStart : setDraftEnd;
    const label =
      field === "start"
        ? t("usage.startTime", "开始时间")
        : t("usage.endTime", "结束时间");

    return (
      <div
        className={cn(
          "rounded-lg border px-3 py-2 transition-all",
          isEndLive
            ? "border-border/30 bg-muted/30 cursor-not-allowed opacity-50"
            : isActive
              ? "border-primary ring-1 ring-primary/30 bg-primary/5 cursor-pointer"
              : "border-border/50 hover:border-border cursor-pointer",
        )}
        onClick={() => {
          if (!isEndLive) setActiveField(field);
        }}
      >
        <div className="mb-1.5 text-[11px] font-medium uppercase tracking-wider text-muted-foreground">
          {label}
        </div>
        <div className="flex items-center gap-1.5">
          <Input
            type="date"
            className={cn(
              "h-7 flex-1 border-0 bg-transparent p-0 text-sm shadow-none focus-visible:ring-0",
              isEndLive && "pointer-events-none",
            )}
            value={dateText[field] ?? fmtDate(ts)}
            min={fmtDate(minTs)}
            max={fmtDate(maxTs)}
            onChange={(e) => {
              if (isEndLive) return;
              const raw = e.target.value;
              const next = parseDateInput(raw, field);
              setDateText((prev) => ({
                ...prev,
                [field]: next == null ? raw : null,
              }));
              if (next == null) return;
              const d = fromTs(next);
              if (field === "start") {
                setDraftStart(next);
                if (
                  !draftLiveEnd &&
                  (!hasEditedCustomDraft ||
                    isSameDay(startDay, endDay) ||
                    next > draftEnd)
                ) {
                  setDraftEnd(getDayBoundaryTs(d, "end"));
                }
              } else if (next < draftStart) {
                setDraftStart(getDayBoundaryTs(d, "start"));
                setDraftEnd(next);
              } else {
                setDraftEnd(next);
              }
              setHasEditedCustomDraft(true);
              setDisplayMonth(new Date(d.getFullYear(), d.getMonth(), 1));
              setError(null);
            }}
            onFocus={() => {
              if (!isEndLive) setActiveField(field);
            }}
            onBlur={(e) => {
              if (e.relatedTarget === confirmButtonRef.current) return;
              setDateText((prev) => ({ ...prev, [field]: null }));
            }}
            readOnly={isEndLive}
          />
          <Input
            type="time"
            step={60}
            className={cn(
              "h-7 w-[90px] flex-none border-0 bg-transparent p-0 text-sm shadow-none focus-visible:ring-0",
              isEndLive && "pointer-events-none",
            )}
            value={fmtTime(ts)}
            onChange={(e) => {
              if (isEndLive) return;
              setTs(parseTimeInput(ts, e.target.value));
              setHasEditedCustomDraft(true);
              setError(null);
            }}
            onFocus={() => {
              if (!isEndLive) setActiveField(field);
            }}
            readOnly={isEndLive}
          />
        </div>
      </div>
    );
  };

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <Button
          type="button"
          variant={selection.preset === "custom" ? "default" : "outline"}
          className="usage-range-trigger h-9 justify-start gap-1.5 text-xs"
          title={triggerLabel}
        >
          <CalendarDays className="h-4 w-4 shrink-0" />
          <span className="truncate flex-1">{triggerLabel}</span>
          <ChevronDown className="h-3.5 w-3.5 shrink-0 opacity-50" />
        </Button>
      </PopoverTrigger>
      <PopoverContent
        className="usage-range-popover w-[620px] max-w-[calc(100vw-2rem)] p-3"
        align="end"
      >
        {/* Preset shortcuts */}
        <div className="flex flex-wrap gap-1.5 pb-2 border-b border-border/40">
          {PRESETS.map((preset) => (
            <Button
              key={preset}
              type="button"
              size="sm"
              variant={selection.preset === preset ? "default" : "outline"}
              className="h-7 px-2.5 text-xs"
              onClick={() => {
                onApply({ preset });
                setOpen(false);
              }}
            >
              {getUsageRangePresetLabel(preset, t)}
            </Button>
          ))}
        </div>

        <div className="usage-range-layout flex flex-col gap-3">
          {/* Left: date fields */}
          <div className="usage-range-fields space-y-2">
            <p className="text-xs text-muted-foreground">
              {t("usage.customRangeHint", "支持日期与时间，最长 30 天")}
            </p>
            {renderField("start")}
            {renderField("end")}

            <label className="flex items-center gap-2 cursor-pointer select-none">
              <Checkbox
                checked={draftLiveEnd}
                onCheckedChange={(checked) => {
                  const live = checked === true;
                  setDraftLiveEnd(live);
                  if (live) {
                    setDraftEnd(Math.floor(Date.now() / 1000));
                    setDateText((prev) => ({ ...prev, end: null }));
                    setActiveField("start");
                  }
                }}
              />
              <span className="text-xs text-muted-foreground">
                {t("usage.liveEndTime", "结束时间跟随当前时刻")}
              </span>
            </label>

            {error && <p className="text-xs text-destructive">{error}</p>}

            <div className="flex gap-2 pt-1">
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="flex-1"
                onClick={() => setOpen(false)}
              >
                {t("common.cancel")}
              </Button>
              <Button
                ref={confirmButtonRef}
                type="button"
                size="sm"
                className="flex-1"
                onMouseDown={(e) => e.preventDefault()}
                onClick={handleApply}
              >
                {t("common.confirm")}
              </Button>
            </div>
          </div>

          {/* Right: calendar */}
          <div className="usage-range-calendar rounded-lg border border-border/50 bg-muted/30 p-2.5">
            {/* Month navigation */}
            <div className="flex items-center justify-between mb-1.5">
              <Button
                type="button"
                size="icon"
                variant="ghost"
                className="h-7 w-7"
                aria-label={t("usage.previousMonth", {
                  defaultValue: "上个月",
                })}
                title={t("usage.previousMonth", { defaultValue: "上个月" })}
                onClick={() =>
                  setDisplayMonth(
                    new Date(
                      displayMonth.getFullYear(),
                      displayMonth.getMonth() - 1,
                      1,
                    ),
                  )
                }
              >
                <ChevronLeft className="h-3.5 w-3.5" aria-hidden="true" />
              </Button>
              <button
                type="button"
                className="text-sm font-medium hover:text-primary transition-colors"
                onClick={goToToday}
                title={t("usage.presetToday", { defaultValue: "当天" })}
              >
                {displayMonth.toLocaleDateString(locale, {
                  year: "numeric",
                  month: "long",
                })}
              </button>
              <Button
                type="button"
                size="icon"
                variant="ghost"
                className="h-7 w-7"
                aria-label={t("usage.nextMonth", { defaultValue: "下个月" })}
                title={t("usage.nextMonth", { defaultValue: "下个月" })}
                onClick={() =>
                  setDisplayMonth(
                    new Date(
                      displayMonth.getFullYear(),
                      displayMonth.getMonth() + 1,
                      1,
                    ),
                  )
                }
              >
                <ChevronRight className="h-3.5 w-3.5" aria-hidden="true" />
              </Button>
            </div>

            {/* Weekday headers */}
            <div className="grid grid-cols-7 text-center text-[11px] text-muted-foreground mb-0.5">
              {weekdayLabels.map((label, i) => (
                <div key={i} className="py-0.5">
                  {label}
                </div>
              ))}
            </div>

            {/* Day grid */}
            <div className="grid grid-cols-7 gap-px">
              {calendarDays.map((day) => {
                const isCurrentMonth =
                  day.getMonth() === displayMonth.getMonth();
                const isToday = isSameDay(day, today);
                const isStart = isSameDay(day, startDay);
                const isEnd = isSameDay(day, endDay);
                const dayStart = startOfDay(day);
                const inRange =
                  dayStart >= startOfDay(startDay) &&
                  dayStart <= startOfDay(endDay);
                const isEndpoint = isStart || isEnd;
                const isOutOfBounds =
                  dayStart < startOfDay(fromTs(minTs)) ||
                  dayStart > fromTs(maxTs);

                return (
                  <button
                    key={day.toISOString()}
                    type="button"
                    aria-label={day.toLocaleDateString(locale)}
                    aria-current={isToday ? "date" : undefined}
                    aria-pressed={isEndpoint}
                    disabled={isOutOfBounds}
                    className={cn(
                      "relative h-7 rounded text-xs transition-colors",
                      !isCurrentMonth && "text-muted-foreground/30",
                      isOutOfBounds &&
                        "cursor-not-allowed text-muted-foreground/30 opacity-50",
                      isCurrentMonth &&
                        !inRange &&
                        !isOutOfBounds &&
                        "hover:bg-muted",
                      inRange && !isEndpoint && "bg-primary/10 text-primary",
                      isEndpoint &&
                        "bg-primary text-primary-foreground font-medium",
                      isToday && !isEndpoint && "ring-1 ring-primary/40",
                    )}
                    onClick={() => handleDatePick(day)}
                  >
                    {day.getDate()}
                  </button>
                );
              })}
            </div>
          </div>
        </div>
      </PopoverContent>
    </Popover>
  );
}
