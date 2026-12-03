import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
const mocks = vi.hoisted(() => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: {},
    configurable: true,
  });
  return { get: vi.fn() };
});
vi.mock("@/lib/api/settings", () => ({
  settingsApi: {
    get: mocks.get,
    getAutoLaunchStatus: async () => false,
    getAppConfigPath: async () =>
      "C:\\Users\\me\\.chimera-plus-plus\\config.json",
  },
}));
vi.mock("@/lib/updater", () => ({ getCurrentVersion: async () => "test" }));
vi.mock("@/contexts/UpdateContext", () => ({ useUpdate: () => ({}) }));
vi.mock("@/components/theme-provider", () => ({
  useTheme: () => ({ theme: "light", setTheme: vi.fn() }),
}));
import { NewSettingsView, configFolder } from "@/views/NewSettingsView";
beforeEach(() => {
  window.history.replaceState(null, "", "#settings-backups");
  mocks.get.mockReset().mockResolvedValue({});
});
it("does not expose cloud sync even when legacy settings enable it", async () => {
  mocks.get.mockResolvedValue({
    webdavSync: { enabled: true, autoSync: true },
    s3Sync: { enabled: true, autoSync: true },
  });
  render(<NewSettingsView />);
  await waitFor(() => expect(mocks.get).toHaveBeenCalledTimes(1));
  // Settings opens at 工具 whatever the hash says; go to the backups section.
  fireEvent.click(screen.getByRole("link", { name: "备份与恢复" }));
  expect(screen.queryByRole("button", { name: /WebDAV|S3/ })).toBeNull();
  expect(screen.getByRole("button", { name: "应用数据库" })).toBeEnabled();
});
it("does not expose a usable sync panel before settings are loaded", () => {
  mocks.get.mockReturnValue(new Promise(() => {}));
  render(<NewSettingsView />);
  expect(screen.queryByRole("button", { name: /WebDAV|S3/ })).toBeNull();
});
it("strips Windows backslash config.json and renders clean data/log/backup/db paths (R2B-03)", async () => {
  expect(configFolder("C:\\Users\\me\\.chimera-plus-plus\\config.json")).toBe(
    "C:\\Users\\me\\.chimera-plus-plus",
  );
  expect(configFolder("C:\\Users\\me\\.chimera-plus-plus\\CONFIG.JSON")).toBe(
    "C:\\Users\\me\\.chimera-plus-plus",
  );
  expect(configFolder("/Users/me/.chimera-plus-plus/config.json")).toBe(
    "/Users/me/.chimera-plus-plus",
  );
  expect(configFolder("C:\\Users\\me\\.chimera-plus-plus")).toBe(
    "C:\\Users\\me\\.chimera-plus-plus",
  );

  render(<NewSettingsView />);
  fireEvent.click(screen.getByRole("link", { name: "通用" }));

  expect(
    await screen.findByText("C:\\Users\\me\\.chimera-plus-plus"),
  ).toBeInTheDocument();
  expect(
    screen.getByText("C:\\Users\\me\\.chimera-plus-plus\\logs"),
  ).toBeInTheDocument();
  expect(
    screen.getByText("C:\\Users\\me\\.chimera-plus-plus\\backups"),
  ).toBeInTheDocument();
  expect(
    screen.getByText("C:\\Users\\me\\.chimera-plus-plus\\chimera.db"),
  ).toBeInTheDocument();
  expect(screen.queryByText(/config\.json\\/)).toBeNull();
});
