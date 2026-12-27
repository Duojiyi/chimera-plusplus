import { StrictMode } from "react";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import {
  afterAll,
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vitest";
import { UsageView } from "@/views/UsageView";
import { usageApi } from "@/lib/api/usage";
import * as usageMetrics from "@/utils/usageMetrics";
import type {
  DailyStats,
  ModelStats,
  SessionSyncResult,
  UsageSummary,
} from "@/types/usage";

vi.mock("@/components/usage/UsageDashboard", () => ({
  UsageDashboard: ({
    refreshIntervalMs,
    rangePreset,
    initialAppType,
  }: {
    refreshIntervalMs: number;
    rangePreset: string;
    initialAppType: string;
  }) => (
    <div data-testid="advanced-usage-dashboard">
      refresh:{refreshIntervalMs} range:{rangePreset} app:{initialAppType}
    </div>
  ),
}));

const originalTauri = vi.hoisted(() => {
  const descriptor = Object.getOwnPropertyDescriptor(
    window,
    "__TAURI_INTERNALS__",
  );
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: {},
    configurable: true,
  });
  return descriptor;
});
vi.mock("@/lib/api/usage", () => ({
  usageApi: {
    syncCodexSessionUsage: vi.fn(),
    syncSessionUsage: vi.fn(),
    getUsageSummary: vi.fn(),
    getUsageTrends: vi.fn(),
    getModelStats: vi.fn(),
    getProviderStats: vi.fn(),
    getUsageByConversation: vi.fn(),
    rebuildCodexUsage: vi.fn(),
  },
}));
const api = vi.mocked(usageApi);
const sync: SessionSyncResult = {
  filesScanned: 2,
  imported: 4,
  skipped: 0,
  suspectedDuplicates: 0,
  deferredFiles: 0,
  errors: [],
};
const summary: UsageSummary = {
  totalRequests: 4,
  totalCost: "0",
  totalInputTokens: 600,
  totalOutputTokens: 400,
  totalCacheCreationTokens: 200,
  totalCacheReadTokens: 800,
  realTotalTokens: 2000,
  successRate: 100,
  cacheHitRate: 0.5,
};
const day: DailyStats = {
  date: "2026-09-18",
  requestCount: 4,
  totalCost: "0",
  totalTokens: 1000,
  totalInputTokens: 600,
  totalOutputTokens: 400,
  totalCacheCreationTokens: 200,
  totalCacheReadTokens: 800,
};
const models: ModelStats[] = [100, 400, 200, 300].map((totalTokens) => ({
  model: `model-${totalTokens}`,
  totalTokens,
  totalCost: totalTokens === 400 ? "0" : "9",
  requestCount: 1,
  avgCostPerRequest: "0",
}));
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}
/** Bar-chart axis labels (the chart is now HTML bars, not an SVG). */
const AXIS = ".usage-bar-column small";
const STALE_STATUS = /^统计未更新，显示上次结果$/;
/** The screen-reader-only live region that announces load progress/results. */
function liveStatus() {
  const region = document.querySelector<HTMLElement>(".usage-live-status");
  expect(region).not.toBeNull();
  expect(region).toHaveAttribute("role", "status");
  return region!;
}
async function loaded(status: RegExp = /^统计加载完成/) {
  await waitFor(() => {
    expect(liveStatus()).toHaveTextContent(status);
    expect(screen.getByRole("button", { name: "刷新用量" })).toBeEnabled();
  });
}
async function openRebuild(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByRole("button", { name: "更多统计操作" }));
  await user.click(await screen.findByRole("menuitem", { name: "重建用量" }));
  return screen.findByRole("dialog", { name: "重建 Codex 用量？" });
}
beforeEach(() => {
  vi.resetAllMocks();
  api.syncCodexSessionUsage.mockResolvedValue(sync);
  api.syncSessionUsage.mockResolvedValue(sync);
  api.getUsageSummary.mockResolvedValue(summary);
  api.getUsageTrends.mockResolvedValue([day]);
  api.getModelStats.mockResolvedValue(models);
  api.getProviderStats.mockResolvedValue([]);
  api.getUsageByConversation.mockRejectedValue(new Error("unavailable"));
  api.rebuildCodexUsage.mockResolvedValue({
    ...sync,
    backupPath: "C:\\backups\\usage.db",
  });
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});
afterAll(() => {
  if (originalTauri)
    Object.defineProperty(window, "__TAURI_INTERNALS__", originalTauri);
  else Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
});

describe("UsageView", () => {
  it("never displays or exports the previous tool's data while switching or after a failed switch", async () => {
    const user = userEvent.setup();
    api.syncCodexSessionUsage.mockResolvedValue({
      ...sync,
      imported: 0,
      skippedLines: 2,
    });
    api.syncSessionUsage.mockResolvedValue({ ...sync, imported: 0 });
    const conversations =
      deferred<Awaited<ReturnType<typeof usageApi.getUsageByConversation>>>();
    api.getUsageByConversation.mockReturnValueOnce(conversations.promise);
    render(<UsageView />);
    await loaded();
    expect(screen.getByText("涉及 2 行记录")).toBeVisible();
    const pending = deferred<UsageSummary>();
    api.getUsageSummary.mockReturnValueOnce(pending.promise);
    const filter = screen.getByRole("group", { name: "应用范围" });
    await user.click(
      within(filter).getByRole("button", { name: "Claude Code" }),
    );
    expect(screen.getByRole("button", { name: "导出 CSV" })).toBeDisabled();
    expect(screen.queryByTitle("2,000 词元")).not.toBeInTheDocument();
    await act(async () => pending.reject(new Error("new tool unavailable")));
    await loaded(/^无法读取用量统计$/);
    expect(screen.getByRole("alert")).toHaveTextContent("new tool unavailable");
    expect(screen.getByRole("button", { name: "导出 CSV" })).toBeDisabled();
    await user.click(screen.getByRole("button", { name: "重试" }));
    await loaded();
    expect(screen.getByRole("button", { name: "导出 CSV" })).toBeEnabled();
    await act(async () =>
      conversations.resolve({
        conversations: [],
        totalConversations: 0,
        matchedConversations: 0,
        unattributedRequests: 2,
        unattributedTokens: 27,
      }),
    );
    expect(screen.queryByText("按对话汇总")).not.toBeInTheDocument();
    expect(api.getUsageByConversation).toHaveBeenCalledTimes(1);
  });

  it("does not silently export a different time range after a failed request", async () => {
    render(<UsageView />);
    await loaded();
    api.getUsageTrends.mockRejectedValueOnce(new Error("range failed"));
    await userEvent.click(screen.getByRole("button", { name: "近 30 天" }));
    await loaded(STALE_STATUS);
    expect(screen.getByRole("button", { name: "导出 CSV" })).toBeDisabled();
  });

  it("exports CSV with a UTF-8 BOM, real line breaks and six correctly ordered columns", async () => {
    api.getUsageTrends.mockResolvedValue([
      day,
      {
        ...day,
        date: "2026-09-19",
        requestCount: 2,
        totalTokens: 30,
        totalInputTokens: 10,
        totalOutputTokens: 20,
        totalCacheCreationTokens: 2,
        totalCacheReadTokens: 3,
      },
    ]);
    vi.stubGlobal(
      "URL",
      class extends URL {
        static createObjectURL = vi.fn(() => "blob:usage-export");
        static revokeObjectURL = vi.fn();
      },
    );
    const click = vi
      .spyOn(HTMLAnchorElement.prototype, "click")
      .mockImplementation(() => {});
    const user = userEvent.setup();
    render(<UsageView />);
    await loaded();
    await user.click(screen.getByRole("button", { name: "导出 CSV" }));
    expect(URL.createObjectURL).toHaveBeenCalledOnce();
    const blob = vi.mocked(URL.createObjectURL).mock.calls[0][0] as Blob;
    expect(blob.type).toBe("text/csv;charset=utf-8");
    const buffer = await new Promise<ArrayBuffer>((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(reader.result as ArrayBuffer);
      reader.onerror = () => reject(reader.error);
      reader.readAsArrayBuffer(blob);
    });
    const bytes = new Uint8Array(buffer);
    expect(Array.from(bytes.slice(0, 3))).toEqual([0xef, 0xbb, 0xbf]);
    expect(Array.from(bytes).filter((byte) => byte === 0x0a)).toHaveLength(2);
    const csv = new TextDecoder().decode(bytes.subarray(3));
    expect(csv).not.toContain("\\n");
    expect(csv).not.toContain("\\ufeff");
    expect(csv.split("\n").map((row) => row.split(","))).toEqual([
      ["日期", "请求数", "总词元", "输入", "输出", "缓存"],
      ["2026-09-18", "4", "2000", "600", "400", "1000"],
      ["2026-09-19", "2", "35", "10", "20", "5"],
    ]);
    expect(click).toHaveBeenCalledOnce();
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:usage-export");
  });

  it("queries the same Codex window, includes cache, and uses all models as the ranking denominator", async () => {
    const user = userEvent.setup();
    render(<UsageView />);
    await loaded();
    const args = api.getUsageSummary.mock.calls.at(-1)!;
    expect(args).toEqual([expect.any(Number), expect.any(Number), "codex"]);
    expect(args[0]).toBeLessThan(args[1]!);
    expect(api.getUsageTrends).toHaveBeenLastCalledWith(...args);
    expect(api.getModelStats).toHaveBeenLastCalledWith(...args);
    expect(api.getUsageSummary).toHaveBeenCalledTimes(2);
    const metrics = within(screen.getByRole("region", { name: "用量总览" }));
    expect(metrics.getByTitle("2,000 词元")).toHaveTextContent("2,000");
    expect(metrics.getByText("缓存命中率")).toBeVisible();
    expect(metrics.getByText("50.0%")).toBeVisible();
    expect(liveStatus()).toHaveTextContent(
      "统计加载完成，近 7 天共 2,000 词元",
    );
    expect(screen.getByText("峰值 09/18 · 2,000")).toBeVisible();
    const ranking = within(
      screen.getByRole("complementary", { name: "按模型排行" }),
    );
    expect(
      ranking.getAllByTitle(/^model-/).map((el) => el.textContent),
    ).toEqual(["model-400", "model-300", "model-200", "model-100"]);
    expect(ranking.getByText("40.0%")).toBeVisible();
    await user.click(ranking.getByRole("button", { name: /查看全部/ }));
    const dialog = within(screen.getByRole("dialog", { name: "全部模型排行" }));
    expect(dialog.getAllByTitle(/^model-/).map((el) => el.textContent)).toEqual(
      ["model-400", "model-300", "model-200", "model-100"],
    );
    expect(dialog.getByText("100 词元")).toBeVisible();
    expect(dialog.getByText("400 词元")).toBeVisible();
    const firstModel = dialog
      .getByTitle("model-400")
      .closest(".usage-model-item")!;
    expect(firstModel.children).toHaveLength(4);
    expect(firstModel.firstElementChild).toHaveAttribute(
      "aria-label",
      "第 1 名",
    );
    await user.click(dialog.getByRole("button", { name: "关闭模型排行" }));
    expect(
      screen.queryByRole("dialog", { name: "全部模型排行" }),
    ).not.toBeInTheDocument();
  });

  it("separates daily totals and token categories into labelled table columns", async () => {
    api.getUsageTrends.mockResolvedValue([
      day,
      {
        ...day,
        date: "2026-09-19",
        requestCount: 0,
        totalInputTokens: 0,
        totalOutputTokens: 0,
        totalCacheCreationTokens: 0,
        totalCacheReadTokens: 0,
      },
      { ...day, date: "2026-09-20", requestCount: 2 },
    ]);
    const user = userEvent.setup();
    render(<UsageView />);
    await loaded();
    await user.click(screen.getByRole("button", { name: "表格" }));
    const scrollRegion = screen.getByRole("region", {
      name: "按日词元汇总表格",
    });
    expect(scrollRegion).toHaveAttribute("tabindex", "0");
    const table = within(
      within(scrollRegion).getByRole("table", { name: "按日词元汇总" }),
    );
    expect(
      table.getAllByRole("columnheader").map((cell) => cell.textContent),
    ).toEqual(["日期", "请求数", "总词元", "输入", "输出", "缓存"]);
    expect(
      table.getAllByRole("rowheader").map((cell) => cell.textContent),
    ).toEqual(["2026-09-20", "2026-09-18"]);
    const row = within(
      table.getByRole("rowheader", { name: "2026-09-18" }).closest("tr")!,
    );
    expect(row.getAllByRole("cell").map((cell) => cell.textContent)).toEqual([
      "4",
      "2,000",
      "600",
      "400",
      "1,000",
    ]);
  });

  it("shows the existing database result while the historical sync is pending", async () => {
    const pending = deferred<SessionSyncResult>();
    api.syncCodexSessionUsage.mockReturnValue(pending.promise);
    render(<UsageView />);

    expect(await screen.findByTitle("2,000 词元")).toBeVisible();
    expect(screen.getByText("正在同步…")).toBeVisible();
    expect(liveStatus()).toHaveTextContent("正在更新统计");
    expect(api.getUsageSummary).toHaveBeenCalled();
    expect(api.syncCodexSessionUsage).toHaveBeenCalledTimes(1);

    await act(async () => pending.resolve(sync));
    await loaded();
  });

  it.each(["reject", "throw"] as const)(
    "keeps existing statistics visible when session sync %ss",
    async (outcome) => {
      const failure = new Error("history unavailable");
      if (outcome === "reject")
        api.syncCodexSessionUsage.mockRejectedValueOnce(failure);
      else
        api.syncCodexSessionUsage.mockImplementationOnce(() => {
          throw failure;
        });

      render(<UsageView />);
      // A failed sync is announced as such, never as a completed load.
      await loaded(/^本机会话同步失败，显示已导入的记录$/);

      expect(screen.getByTitle("2,000 词元")).toBeVisible();
      const alert = screen.getByRole("alert");
      expect(alert).toHaveTextContent("本机会话同步失败");
      expect(alert).toHaveTextContent("下方是已导入的记录，可能不是最新。");
      expect(alert).toHaveTextContent("history unavailable");
    },
  );

  it("renders the first and last labels for a sparse 30-day axis", async () => {
    api.getUsageTrends.mockResolvedValue(
      Array.from({ length: 30 }, (_, index) => ({
        ...day,
        date: new Date(Date.UTC(2026, 7, 20 + index)).toISOString(),
      })),
    );
    render(<UsageView />);
    await loaded();
    await userEvent.click(screen.getByRole("button", { name: "柱状图" }));
    for (const label of ["08/20", "08/27", "09/03", "09/10", "09/18"]) {
      expect(screen.getByText(label, { selector: AXIS })).toBeVisible();
    }
    expect(
      screen.queryByText("08/21", { selector: AXIS }),
    ).not.toBeInTheDocument();
  });

  it("starts on the seven-day chart and offers a weekday-aligned calendar and a table", async () => {
    api.getUsageTrends.mockResolvedValue([
      day,
      {
        ...day,
        date: "2026-09-19",
        requestCount: 0,
        totalInputTokens: 0,
        totalOutputTokens: 0,
        totalCacheCreationTokens: 0,
        totalCacheReadTokens: 0,
      },
    ]);
    const user = userEvent.setup();
    render(<UsageView />);
    await loaded();
    expect(screen.getByRole("button", { name: "柱状图" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByRole("button", { name: "近 7 天" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    await user.click(screen.getByRole("button", { name: "日历" }));
    expect(screen.getByRole("button", { name: "日历" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    const calendar = screen.getByRole("img", {
      name: /每日词元热力图，2 天中 1 天有词元/,
    });
    const friday = within(calendar).getByTitle(
      "2026-09-18 · 2,000 词元 · 4 次请求",
    );
    const saturday = within(calendar).getByTitle(
      "2026-09-19 · 0 词元 · 0 次请求",
    );
    expect(calendar.children[11]).toBe(friday);
    expect(friday).toHaveAttribute("data-level", "4");
    expect(saturday).toHaveAttribute("data-level", "0");
    await user.click(screen.getByRole("button", { name: "表格" }));
    expect(screen.getByRole("table", { name: "按日词元汇总" })).toBeVisible();
  });

  it("labels today's buckets by hour and retains the loaded range when switching fails", async () => {
    const user = userEvent.setup();
    render(<UsageView />);
    await loaded();
    api.getUsageTrends.mockResolvedValue([
      { ...day, date: "2026-09-18T09:00:00+08:00" },
    ]);
    expect(screen.getByRole("button", { name: "今日" })).toHaveTextContent(
      "今日",
    );
    await user.click(screen.getByRole("button", { name: "今日" }));
    await loaded(/^统计加载完成，今日共/);
    expect(screen.getByText("峰值 09:00 · 2,000")).toBeVisible();
    expect(screen.getByText("每小时词元")).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "日历" }),
    ).not.toBeInTheDocument();
    expect(
      await screen.findByTestId("advanced-usage-dashboard"),
    ).toHaveTextContent("range:today");
    expect(screen.getByText("09:00", { selector: AXIS })).toBeInTheDocument();
    const args = api.getUsageSummary.mock.calls.at(-1)!;
    expect(api.getUsageTrends).toHaveBeenLastCalledWith(...args);
    expect(api.getModelStats).toHaveBeenLastCalledWith(...args);
    expect(args[2]).toBe("codex");
    expect(new Date(args[0]! * 1000).getHours()).toBe(0);
    api.getUsageSummary.mockRejectedValueOnce(new Error("range offline"));
    await user.click(screen.getByRole("button", { name: "近 7 天" }));
    await loaded(STALE_STATUS);
    expect(screen.getByRole("alert")).toHaveTextContent(
      "下方仍是上次成功读取的结果（今日）",
    );
    expect(screen.getByRole("alert")).toHaveTextContent("range offline");
    expect(screen.getByTestId("advanced-usage-dashboard")).toHaveTextContent(
      "range:today",
    );
    expect(document.querySelector(".usage-status-period")).toHaveTextContent(
      /^今日/,
    );
    expect(screen.getByText("峰值 09:00 · 2,000")).toBeVisible();
    expect(screen.getByRole("button", { name: "近 7 天" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
  });

  it("keeps optional results from the displayed window when the new trend fails", async () => {
    const user = userEvent.setup();
    const provider = {
      providerId: "old",
      providerName: "旧范围线路",
      requestCount: 4,
      totalTokens: 2000,
      totalCost: "0",
      successRate: 100,
      avgLatencyMs: 1,
    };
    api.getProviderStats.mockResolvedValue([provider]);
    api.getUsageByConversation.mockResolvedValue({
      conversations: [],
      totalConversations: 0,
      matchedConversations: 0,
      unattributedRequests: 4,
      unattributedTokens: 2000,
    });
    render(<UsageView />);
    await loaded();
    expect(await screen.findByText(provider.providerName)).toBeVisible();
    const oldWindow = api.getUsageSummary.mock.lastCall!.slice(0, 2);
    await waitFor(() =>
      expect(api.getUsageByConversation).toHaveBeenLastCalledWith(
        ...oldWindow,
        undefined,
      ),
    );
    const conversationCalls = api.getUsageByConversation.mock.calls.length;

    api.getProviderStats.mockResolvedValue([
      { ...provider, providerId: "new", providerName: "新范围线路" },
    ]);
    api.getUsageTrends.mockRejectedValueOnce(new Error("trend unavailable"));
    await user.click(screen.getByRole("button", { name: "近 30 天" }));
    await loaded(STALE_STATUS);
    expect(api.getProviderStats.mock.lastCall!.slice(0, 2)).not.toEqual(
      oldWindow,
    );
    expect(screen.getByText(provider.providerName)).toBeVisible();
    expect(screen.queryByText("新范围线路")).not.toBeInTheDocument();
    expect(api.getUsageByConversation).toHaveBeenCalledTimes(conversationCalls);
  });

  it.each([86400, 86401, 88200])(
    "uses the backend grain for a %i-second today query and retains it on failed refresh",
    async (duration) => {
      const start = Date.parse("2026-11-01T00:00:00-04:00") / 1000;
      const actualWindow = usageMetrics.usageWindow;
      const windowMock = vi
        .spyOn(usageMetrics, "usageWindow")
        .mockImplementation((range, now) =>
          range === "today"
            ? { start, end: start + duration }
            : actualWindow(range, now),
        );
      const user = userEvent.setup();
      render(<UsageView />);
      await loaded();
      api.getUsageTrends.mockResolvedValue([
        { ...day, date: "2026-11-01T00:00:00-04:00" },
      ]);
      await user.click(screen.getByRole("button", { name: "今日" }));
      await waitFor(() =>
        expect(api.getUsageTrends).toHaveBeenLastCalledWith(
          start,
          start + duration,
          "codex",
        ),
      );
      await loaded();
      expect(api.getUsageTrends).toHaveBeenLastCalledWith(
        start,
        start + duration,
        "codex",
      );
      const hourly = duration <= 86400;
      const heading = hourly ? "每小时词元" : "每日词元";
      const label = hourly ? "00:00" : "11/01";
      expect(screen.getByText(heading)).toBeVisible();
      expect(screen.getByText(`峰值 ${label} · 2,000`)).toBeVisible();
      if (!hourly) {
        expect(screen.getByRole("button", { name: "日历" })).toHaveAttribute(
          "aria-pressed",
          "false",
        );
      }
      expect(screen.getByText(label, { selector: AXIS })).toBeVisible();
      expect(liveStatus()).toHaveTextContent(/^统计加载完成，今日共/);

      // A new query with the opposite grain must not relabel the retained data.
      windowMock.mockReturnValue({
        start,
        end: start + (hourly ? 88200 : 3600),
      });
      const pending = deferred<UsageSummary>();
      api.syncCodexSessionUsage.mockResolvedValueOnce({ ...sync, imported: 0 });
      api.getUsageSummary.mockReturnValueOnce(pending.promise);
      await user.click(screen.getByRole("button", { name: "刷新用量" }));
      expect(screen.getByText(heading)).toBeVisible();
      await act(async () => pending.reject(new Error("refresh offline")));
      await loaded(STALE_STATUS);
      expect(screen.getByRole("alert")).toHaveTextContent(
        "下方仍是上次成功读取的结果（今日）",
      );
      expect(document.querySelector(".usage-status-period")).toHaveTextContent(
        /^今日/,
      );
      expect(screen.getByText(heading)).toBeVisible();
      expect(screen.getByText(`峰值 ${label} · 2,000`)).toBeVisible();
    },
  );

  it("reuses the initial sync across StrictMode effects and range changes", async () => {
    const user = userEvent.setup();
    const pending = deferred<SessionSyncResult>();
    api.syncCodexSessionUsage.mockReturnValue(pending.promise);
    render(
      <StrictMode>
        <UsageView />
      </StrictMode>,
    );
    expect(liveStatus()).toHaveTextContent("正在更新统计");
    expect(screen.getByRole("button", { name: "刷新用量" })).toBeDisabled();
    await user.click(screen.getByRole("button", { name: "今日" }));
    expect(api.syncCodexSessionUsage).toHaveBeenCalledTimes(1);
    expect(api.getUsageSummary).toHaveBeenCalled();
    await act(async () => pending.resolve(sync));
    await loaded(/^统计加载完成，今日共/);
    expect(api.getUsageSummary).toHaveBeenCalledTimes(4);
    expect(screen.getByRole("button", { name: "刷新用量" })).toBeEnabled();
  });

  it.each(["resolve", "reject"] as const)(
    "ignores a stale request that later %ss",
    async (outcome) => {
      const user = userEvent.setup();
      render(<UsageView />);
      await loaded();
      const stale = deferred<UsageSummary>();
      api.getUsageSummary.mockReturnValueOnce(stale.promise);
      await user.click(screen.getByRole("button", { name: "近 30 天" }));
      api.getUsageSummary.mockResolvedValueOnce({
        ...summary,
        realTotalTokens: 9000,
      });
      await user.click(screen.getByRole("button", { name: "今日" }));
      await loaded(/^统计加载完成，今日共 9,000 词元/);
      await act(async () => {
        if (outcome === "resolve")
          stale.resolve({ ...summary, realTotalTokens: 7000 });
        else stale.reject(new Error("stale failure"));
      });
      expect(screen.getByTitle("9,000 词元")).toBeVisible();
      expect(liveStatus()).toHaveTextContent("统计加载完成，今日共 9,000 词元");
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    },
  );

  it("keeps rebuild behind its menu and confirmation, then reports the backup and reloads", async () => {
    const user = userEvent.setup();
    render(<UsageView />);
    await loaded();
    const dialog = await openRebuild(user);
    expect(dialog).toHaveTextContent("先备份当前数据库");
    expect(dialog).toHaveTextContent("代理记录和其他本地数据不会被删除");
    expect(api.rebuildCodexUsage).not.toHaveBeenCalled();
    await user.click(within(dialog).getByRole("button", { name: "取消" }));
    expect(api.rebuildCodexUsage).not.toHaveBeenCalled();
    const pending =
      deferred<Awaited<ReturnType<typeof usageApi.rebuildCodexUsage>>>();
    api.rebuildCodexUsage.mockReturnValueOnce(pending.promise);
    const confirmed = await openRebuild(user);
    await user.click(
      within(confirmed).getByRole("button", { name: "备份并重建" }),
    );
    expect(api.rebuildCodexUsage).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: "今日" })).toBeDisabled();
    expect(screen.getByText("正在备份并重建…")).toBeVisible();
    const refresh = screen.getByRole("button", { name: "刷新用量" });
    expect(refresh).toBeDisabled();
    expect(refresh.querySelector("svg")).toHaveClass("spin");
    expect(screen.getByRole("button", { name: "更多统计操作" })).toBeDisabled();
    await act(async () =>
      pending.resolve({ ...sync, backupPath: "C:\\backups\\usage.db" }),
    );
    expect(await screen.findByText(/重建完成/)).toBeVisible();
    expect(screen.queryByText("正在备份并重建…")).not.toBeInTheDocument();
    expect(refresh).toBeEnabled();
    expect(refresh.querySelector("svg")).not.toHaveClass("spin");
    expect(screen.getByText("重建前备份：usage.db")).toHaveAttribute(
      "title",
      "C:\\backups\\usage.db",
    );
    expect(api.getUsageSummary).toHaveBeenCalledTimes(3);
    expect(api.syncCodexSessionUsage).toHaveBeenCalledTimes(1);
    expect(await openRebuild(user)).toBeVisible();
  });

  it.each(["success", "error"])(
    "never offers a Codex-only rebuild or its %s notice on other tools",
    async (outcome) => {
      const user = userEvent.setup();
      if (outcome === "error") {
        api.rebuildCodexUsage.mockRejectedValueOnce(new Error("backup failed"));
      }
      render(<UsageView />);
      await loaded();
      const dialog = await openRebuild(user);
      await user.click(
        within(dialog).getByRole("button", { name: "备份并重建" }),
      );
      expect(
        await screen.findByText(
          outcome === "error" ? /重建未完成/ : /重建完成/,
        ),
      ).toBeVisible();
      await loaded();
      const filters = within(screen.getByRole("group", { name: "应用范围" }));
      for (const name of ["Claude Code", "全部"]) {
        await user.click(
          filters.getByRole("button", { name: new RegExp(name) }),
        );
        await loaded();
        expect(
          screen.queryByRole("button", { name: "更多统计操作" }),
        ).not.toBeInTheDocument();
        expect(
          screen.queryByText(/重建未完成|重建完成|重新尝试/),
        ).not.toBeInTheDocument();
      }
      await user.click(filters.getByRole("button", { name: "Codex" }));
      await loaded();
      expect(
        screen.getByRole("button", { name: "更多统计操作" }),
      ).toBeEnabled();
      expect(screen.queryByText(/重建未完成|重建完成/)).not.toBeInTheDocument();
      expect(api.rebuildCodexUsage).toHaveBeenCalledTimes(1);
    },
  );

  it("offers a confirmed retry after rebuild failure without losing previous data", async () => {
    const user = userEvent.setup();
    api.rebuildCodexUsage.mockRejectedValueOnce(new Error("backup failed"));
    render(<UsageView />);
    await loaded();
    const dialog = await openRebuild(user);
    await user.click(
      within(dialog).getByRole("button", { name: "备份并重建" }),
    );
    expect(await screen.findByText(/重建未完成/)).toBeVisible();
    expect(screen.getByTitle("2,000 词元")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "重新尝试" }));
    expect(
      screen.getByRole("dialog", { name: "重建 Codex 用量？" }),
    ).toBeVisible();
    expect(api.rebuildCodexUsage).toHaveBeenCalledTimes(1);
  });

  it("distinguishes an initial failure from an empty successful retry", async () => {
    const user = userEvent.setup();
    api.syncCodexSessionUsage.mockResolvedValueOnce({ ...sync, imported: 0 });
    api.getUsageSummary.mockRejectedValueOnce(new Error("offline"));
    render(<UsageView />);
    await loaded(/^无法读取用量统计$/);
    expect(screen.getByRole("alert")).toHaveTextContent("无法读取用量统计");
    expect(screen.getByRole("alert")).toHaveTextContent("offline");
    expect(
      screen.queryByRole("region", { name: /没有 Codex 用量记录/ }),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("暂无模型统计")).not.toBeInTheDocument();
    api.getUsageSummary.mockResolvedValue({
      ...summary,
      totalRequests: 0,
      realTotalTokens: 0,
      totalInputTokens: 0,
      totalOutputTokens: 0,
      totalCacheCreationTokens: 0,
      totalCacheReadTokens: 0,
    });
    api.getUsageTrends.mockResolvedValue([]);
    api.getModelStats.mockResolvedValue([]);
    await user.click(screen.getByRole("button", { name: "重试" }));
    await loaded();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(
      screen.getByRole("region", { name: /没有 Codex 用量记录/ }),
    ).toBeVisible();
    expect(
      screen.queryByRole("complementary", { name: "按模型排行" }),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "导出 CSV" })).toBeDisabled();
  });
});

it("does not paint token bars for zero usage", async () => {
  api.getUsageTrends.mockResolvedValue([
    {
      ...day,
      totalTokens: 0,
      totalInputTokens: 0,
      totalOutputTokens: 0,
      totalCacheCreationTokens: 0,
      totalCacheReadTokens: 0,
    },
  ]);
  render(<UsageView />);
  await loaded();
  await userEvent.click(screen.getByRole("button", { name: "柱状图" }));
  expect(screen.getByText("近 7 天没有词元用量")).toBeVisible();
  const bars = document.querySelectorAll<HTMLElement>(".usage-bar");
  expect(bars.length).toBeGreaterThan(0);
  bars.forEach((bar) => expect(bar.style.height).toBe("0%"));
});

it("shows the inline Codex details using the overview range and leaves polling off", async () => {
  render(<UsageView />);
  const details = screen.getByRole("region", { name: "成本与请求明细" });
  expect(
    await within(details).findByTestId("advanced-usage-dashboard"),
  ).toHaveTextContent("refresh:0 range:7d app:codex");
});

it("drains pendingAllSync with syncSessionUsage() even after switching codex -> claude -> codex while codex sync is in flight (R2B-10)", async () => {
  const user = userEvent.setup();
  const codexSync = deferred<SessionSyncResult>();
  api.syncCodexSessionUsage.mockReturnValueOnce(codexSync.promise);
  api.syncSessionUsage.mockResolvedValueOnce(sync);

  render(<UsageView />);
  await waitFor(() =>
    expect(api.syncCodexSessionUsage).toHaveBeenCalledTimes(1),
  );

  const filterBar = screen.getByRole("group", { name: "应用范围" });
  await user.click(
    within(filterBar).getByRole("button", { name: "Claude Code" }),
  );
  await user.click(within(filterBar).getByRole("button", { name: "Codex" }));

  // Complete initial Codex sync -> queued pendingAllSync must invoke syncSessionUsage(), NOT re-run syncCodexSessionUsage().
  await act(async () => codexSync.resolve({ ...sync, imported: 0 }));

  await waitFor(() => expect(api.syncSessionUsage).toHaveBeenCalledTimes(1));
  expect(api.syncCodexSessionUsage).toHaveBeenCalledTimes(1);
});

it("only sets syncedAllOnce after syncSessionUsage() succeeds so failures can retry on later app switches (R2B-10)", async () => {
  const user = userEvent.setup();
  api.syncSessionUsage
    .mockRejectedValueOnce(new Error("transient sync error"))
    .mockResolvedValueOnce({ ...sync, imported: 0 });

  render(<UsageView />);
  await loaded();

  const filterBar = screen.getByRole("group", { name: "应用范围" });
  await user.click(
    within(filterBar).getByRole("button", { name: "Claude Code" }),
  );
  await waitFor(() => expect(api.syncSessionUsage).toHaveBeenCalledTimes(1));
  await waitFor(() =>
    expect(screen.getByRole("button", { name: "刷新用量" })).toBeEnabled(),
  );

  // Because the first syncSessionUsage() failed, switching to Gemini must retry it.
  await user.click(
    within(filterBar).getByRole("button", { name: "Gemini CLI" }),
  );
  await waitFor(() => expect(api.syncSessionUsage).toHaveBeenCalledTimes(2));
  await waitFor(() =>
    expect(screen.getByRole("button", { name: "刷新用量" })).toBeEnabled(),
  );

  // Once it has succeeded, subsequent non-Codex switches do not re-trigger syncSessionUsage().
  await user.click(within(filterBar).getByRole("button", { name: "全部应用" }));
  await waitFor(() =>
    expect(screen.getByRole("button", { name: "刷新用量" })).toBeEnabled(),
  );
  expect(api.syncSessionUsage).toHaveBeenCalledTimes(2);
});
