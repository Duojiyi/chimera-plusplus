import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { DatabaseRecoveryPanel } from "@/components/settings/DatabaseRecoveryPanel";
import { backupsApi, settingsApi } from "@/lib/api/settings";
import { promptCodexImportReview } from "@/utils/codexImportReview";
import { toast } from "sonner";
vi.mock("@/lib/api/settings", () => ({
  settingsApi: { getCodexImportReview: vi.fn() },
  backupsApi: {
    listDbBackups: vi.fn(),
    createDbBackup: vi.fn(),
    restoreDbBackup: vi.fn(),
    deleteDbBackup: vi.fn(),
  },
}));
vi.mock("@/utils/codexImportReview", () => ({
  promptCodexImportReview: vi.fn(),
}));
vi.mock("sonner", () => ({ toast: { success: vi.fn() } }));
function mount(onRestored = vi.fn()) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  render(
    <QueryClientProvider client={client}>
      <DatabaseRecoveryPanel onRestored={onRestored} />
    </QueryClientProvider>,
  );
  return onRestored;
}
beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(settingsApi.getCodexImportReview).mockResolvedValue(null);
  vi.mocked(backupsApi.listDbBackups).mockResolvedValue([
    { filename: "saved.db", createdAt: "2026-10-03", sizeBytes: 2048 },
  ]);
  vi.mocked(backupsApi.restoreDbBackup).mockResolvedValue("safety.db");
});
describe("database recovery", () => {
  it("recovers a dismissed review on remount and clears the prompt only after confirmation", async () => {
    vi.mocked(settingsApi.getCodexImportReview).mockResolvedValue({
      reviewId: "persisted",
      providers: [],
    });
    mount();
    const button = await screen.findByRole("button", { name: "重新审核" });
    expect(promptCodexImportReview).not.toHaveBeenCalled();
    fireEvent.click(button);
    await waitFor(() => expect(promptCodexImportReview).toHaveBeenCalledOnce());
    expect(button).toBeInTheDocument();
    vi.mocked(settingsApi.getCodexImportReview).mockResolvedValue(null);
    act(() => {
      window.dispatchEvent(new Event("chimera-codex-review-changed"));
    });
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "重新审核" })).toBeNull(),
    );
    expect(backupsApi.restoreDbBackup).not.toHaveBeenCalled();
  });

  it("keeps a retry action when the pending review cannot be read", async () => {
    vi.mocked(settingsApi.getCodexImportReview).mockRejectedValueOnce(
      new Error("private-config-path"),
    );
    mount();
    fireEvent.click(
      await screen.findByRole("button", { name: "重试读取审核状态" }),
    );
    await waitFor(() =>
      expect(settingsApi.getCodexImportReview).toHaveBeenCalledTimes(2),
    );
    expect(screen.queryByText(/private-config-path/)).not.toBeInTheDocument();
  });

  it("only reads on mount and requires confirmation before restoring and refreshing", async () => {
    const restored = mount();
    fireEvent.click(
      await screen.findByRole("button", { name: "恢复 saved.db" }),
    );
    expect(backupsApi.restoreDbBackup).not.toHaveBeenCalled();
    expect(backupsApi.createDbBackup).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "确认恢复数据库" }));
    await waitFor(() => expect(restored).toHaveBeenCalledOnce());
    expect(backupsApi.restoreDbBackup).toHaveBeenCalledExactlyOnceWith(
      "saved.db",
    );
    expect(promptCodexImportReview).toHaveBeenCalledOnce();
  });
  it("reports partial restore, refreshes, closes confirmation and never claims full success", async () => {
    vi.mocked(backupsApi.restoreDbBackup).mockRejectedValue({
      dbRestored: true,
      backupId: "safe.db",
      warning: "failed",
    });
    const restored = mount();
    fireEvent.click(
      await screen.findByRole("button", { name: "恢复 saved.db" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "确认恢复数据库" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("不要重复恢复");
    await waitFor(() => expect(restored).toHaveBeenCalledOnce());
    expect(toast.success).not.toHaveBeenCalled();
    expect(
      screen.queryByRole("button", { name: "确认恢复数据库" }),
    ).not.toBeInTheDocument();
  });
  it("shows the backend's refusal reason but never raw native errors", async () => {
    vi.mocked(backupsApi.restoreDbBackup).mockRejectedValueOnce(
      "配置错误: 请关闭接管并停止代理后再恢复该备份。",
    );
    mount();
    fireEvent.click(
      await screen.findByRole("button", { name: "恢复 saved.db" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "确认恢复数据库" }));
    // The confirm dialog stays open (modal), so query the notice by text.
    expect(
      await screen.findByText("请关闭接管并停止代理后再恢复该备份。"),
    ).toBeInTheDocument();
    vi.mocked(backupsApi.restoreDbBackup).mockRejectedValueOnce(
      new Error("IO 错误: C:\\private: 拒绝访问。"),
    );
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "确认恢复数据库" }),
      ).toBeEnabled(),
    );
    fireEvent.click(screen.getByRole("button", { name: "确认恢复数据库" }));
    expect(
      await screen.findByText("数据库备份操作失败，未确认完成，请刷新后重试。"),
    ).toBeInTheDocument();
    expect(screen.queryByText(/private/)).not.toBeInTheDocument();
  });
  it("does not present a failed list as empty and allows retry", async () => {
    vi.mocked(backupsApi.listDbBackups).mockRejectedValueOnce(
      new Error("private path"),
    );
    mount();
    expect(await screen.findByRole("alert")).toHaveTextContent("读取失败");
    expect(screen.queryByText("暂无数据库备份。")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "刷新数据库备份" }));
    await screen.findByRole("button", { name: "恢复 saved.db" });
  });
  it("deletes only after confirmation without restoring", async () => {
    mount();
    fireEvent.click(
      await screen.findByRole("button", { name: "删除 saved.db" }),
    );
    expect(backupsApi.deleteDbBackup).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "确认删除数据库备份" }));
    await waitFor(() =>
      expect(backupsApi.deleteDbBackup).toHaveBeenCalledWith("saved.db"),
    );
    expect(backupsApi.restoreDbBackup).not.toHaveBeenCalled();
  });
});

it("locks duplicate database restores until completion", async () => {
  let finish!: (id: string) => void;
  vi.mocked(backupsApi.restoreDbBackup).mockReturnValue(
    new Promise((resolve) => {
      finish = resolve;
    }),
  );
  mount();
  fireEvent.click(await screen.findByRole("button", { name: "恢复 saved.db" }));
  const confirm = screen.getByRole("button", { name: "确认恢复数据库" });
  fireEvent.click(confirm);
  fireEvent.click(confirm);
  expect(backupsApi.restoreDbBackup).toHaveBeenCalledTimes(1);
  expect(confirm).toBeDisabled();
  await act(async () => finish("safety.db"));
  await waitFor(() =>
    expect(
      screen.getByRole("button", { name: "创建数据库备份" }),
    ).toBeEnabled(),
  );
});
