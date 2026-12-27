import { ThemeProvider } from "@/components/theme-provider";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { NewSettingsView } from "@/views/NewSettingsView";
import { liveBackupsApi } from "@/lib/api/liveBackups";
vi.mock("@/lib/api/liveBackups", () => ({
  liveBackupsApi: {
    list: vi.fn(),
    create: vi.fn(),
    restore: vi.fn(),
    delete: vi.fn(),
  },
}));

const { checkUpdateMock, installUpdateMock, toastInfoMock, useUpdateMock } =
  vi.hoisted(() => ({
    checkUpdateMock: vi.fn(),
    installUpdateMock: vi.fn(),
    toastInfoMock: vi.fn(),
    useUpdateMock: vi.fn(),
  }));

vi.mock("@/contexts/UpdateContext", () => ({
  useUpdate: () => useUpdateMock(),
}));

vi.mock("sonner", () => ({
  toast: {
    info: toastInfoMock,
    error: vi.fn(),
    success: vi.fn(),
  },
}));

describe("settings application update", () => {
  beforeEach(() => {
    window.localStorage.removeItem("cc-switch-theme");
    vi.stubGlobal(
      "matchMedia",
      vi.fn(() => ({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      })),
    );

    useUpdateMock.mockReturnValue({
      hasUpdate: true,
      updateInfo: {
        currentVersion: "2.0.12",
        availableVersion: "2.0.13",
        notes: "First fix\nSecond fix",
      },
      isChecking: false,
      error: null,
      lastCheckedAt: Date.now(),
      stagedVersion: null,
      isStaging: false,
      checkUpdate: checkUpdateMock,
      installUpdate: installUpdateMock,
      isInstalling: false,
      downloadProgress: null,
    });
  });

  it("starts the download and install flow directly from the update button", async () => {
    installUpdateMock.mockResolvedValueOnce("unavailable");
    render(
      <ThemeProvider>
        <NewSettingsView />
      </ThemeProvider>,
    );
    fireEvent.click(screen.getByRole("link", { name: "更新" }));

    expect(screen.getByText(/First fix/)).toHaveTextContent(
      "First fix Second fix",
    );
    fireEvent.click(
      screen.getByRole("button", { name: /\u4e0b\u8f7d\u5e76\u5b89\u88c5/ }),
    );

    await waitFor(() => {
      expect(installUpdateMock).toHaveBeenCalledTimes(1);
    });
    expect(toastInfoMock).toHaveBeenCalledWith(
      "\u8be5\u66f4\u65b0\u5df2\u4e0d\u53ef\u7528",
      {
        description: "\u5df2\u91cd\u65b0\u68c0\u67e5\u66f4\u65b0",
      },
    );
  });

  it.each([
    ["portable", "手动下载", "便携版"],
    ["unknown", "重新检查", "无法识别"],
  ] as const)(
    "never promises an automatic install for %s",
    (delivery, label, reason) => {
      useUpdateMock.mockReturnValue({ ...useUpdateMock(), delivery });
      render(
        <ThemeProvider>
          <NewSettingsView />
        </ThemeProvider>,
      );
      fireEvent.click(screen.getByRole("link", { name: "更新" }));
      expect(screen.getByRole("button", { name: label })).toBeEnabled();
      expect(
        document.querySelector(".settings-app-update-copy"),
      ).toHaveTextContent(reason);
      expect(screen.queryByText(/下载并安装|安装并重启/)).toBeNull();
    },
  );

  it("changes the primary action after the package has been staged", () => {
    useUpdateMock.mockReturnValue({
      hasUpdate: true,
      updateInfo: {
        currentVersion: "2.0.12",
        availableVersion: "2.0.13",
        notes: "First fix",
      },
      isChecking: false,
      error: null,
      lastCheckedAt: Date.now(),
      stagedVersion: "2.0.13",
      isStaging: false,
      checkUpdate: checkUpdateMock,
      installUpdate: installUpdateMock,
      isInstalling: false,
      downloadProgress: null,
    });
    render(
      <ThemeProvider>
        <NewSettingsView />
      </ThemeProvider>,
    );
    fireEvent.click(screen.getByRole("link", { name: "更新" }));

    expect(
      screen.getByRole("button", { name: /\u5b89\u88c5\u5e76\u91cd\u542f/ }),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        "\u66f4\u65b0\u5305\u5df2\u4e0b\u8f7d\u5e76\u901a\u8fc7\u9a8c\u8bc1\uff0c\u5b89\u88c5\u540e\u5e94\u7528\u5c06\u81ea\u52a8\u91cd\u542f",
      ),
    ).toBeInTheDocument();
  });

  it("shows background bytes without inventing a percentage or disabling installation", () => {
    useUpdateMock.mockReturnValue({
      hasUpdate: true,
      updateInfo: { currentVersion: "2.0.12", availableVersion: "2.0.13" },
      isChecking: false,
      error: null,
      lastCheckedAt: Date.now(),
      stagedVersion: null,
      isStaging: true,
      checkUpdate: checkUpdateMock,
      installUpdate: installUpdateMock,
      isInstalling: false,
      downloadProgress: { downloaded: 1048576, total: null, phase: "transfer" },
    });
    render(
      <ThemeProvider>
        <NewSettingsView />
      </ThemeProvider>,
    );
    fireEvent.click(screen.getByRole("link", { name: "更新" }));
    expect(screen.getByRole("progressbar")).not.toHaveAttribute(
      "aria-valuenow",
    );
    expect(screen.getByText("已下载 1.0 MiB")).toBeVisible();
    expect(screen.getByRole("button", { name: "下载并安装" })).toBeEnabled();
  });

  it("shows progress from the shared update context", () => {
    useUpdateMock.mockReturnValue({
      hasUpdate: true,
      updateInfo: {
        currentVersion: "2.0.12",
        availableVersion: "2.0.13",
        notes: "First fix",
      },
      isChecking: false,
      error: null,
      lastCheckedAt: Date.now(),
      stagedVersion: null,
      isStaging: false,
      checkUpdate: checkUpdateMock,
      installUpdate: installUpdateMock,
      isInstalling: true,
      downloadProgress: { downloaded: 50, total: 100 },
    });
    render(
      <ThemeProvider>
        <NewSettingsView />
      </ThemeProvider>,
    );
    fireEvent.click(screen.getByRole("link", { name: "更新" }));

    expect(screen.getByRole("progressbar")).toHaveAttribute(
      "aria-valuenow",
      "50",
    );
    expect(screen.getByRole("progressbar")).toHaveAccessibleName(
      "\u5e94\u7528\u66f4\u65b0\u4e0b\u8f7d\u8fdb\u5ea6",
    );
    expect(
      document.querySelector(".settings-app-update-progress > span"),
    ).toHaveTextContent(/^50%$/);
    // The phase is announced through the polite live region next to the title.
    const copy = document.querySelector(".settings-app-update-copy");
    expect(copy).toHaveAttribute("aria-live", "polite");
    expect(copy).toHaveTextContent(
      "\u6b63\u5728\u4e0b\u8f7d\u66f4\u65b0\u5305\uff0c\u5b8c\u6210\u540e\u81ea\u52a8\u5b89\u88c5\u5e76\u91cd\u542f",
    );
    expect(
      screen.getByRole("button", { name: /\u6b63\u5728\u66f4\u65b0\u2026/ }),
    ).toBeDisabled();
  });
  it("does not load backups while the capability is disabled", () => {
    render(
      <ThemeProvider>
        <NewSettingsView />
      </ThemeProvider>,
    );
    fireEvent.click(screen.getByRole("link", { name: "备份与恢复" }));
    expect(
      screen.queryByRole("region", { name: "Codex 配置备份" }),
    ).not.toBeInTheDocument();
    expect(liveBackupsApi.list).not.toHaveBeenCalled();
  });
  it("connects the backup panel when the capability is enabled", async () => {
    vi.mocked(liveBackupsApi.list).mockResolvedValue([]);
    render(
      <ThemeProvider>
        <NewSettingsView liveBackupsEnabled />
      </ThemeProvider>,
    );
    fireEvent.click(screen.getByRole("link", { name: "备份与恢复" }));
    expect(await screen.findByText("暂无 Codex 配置备份。")).toBeVisible();
    expect(
      screen.getByRole("region", { name: "Codex 配置备份" }),
    ).toBeInTheDocument();
    expect(liveBackupsApi.list).toHaveBeenCalledWith("codex");
  });
});
