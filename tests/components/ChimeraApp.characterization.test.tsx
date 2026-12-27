// Characterization of root-level flows that had only text-matching coverage.
// These pin today's behaviour so the ChimeraApp decomposition stays a pure
// refactor; a deliberate behaviour change must update them explicitly.
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Provider } from "@/types";
import { activityStorageKey } from "@/chimeraUtils";

const mocks = vi.hoisted(() => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: {},
    configurable: true,
  });
  return {
    getAll: vi.fn(),
    getResolution: vi.fn(),
    switchProvider: vi.fn(),
    fetchModels: vi.fn(),
    testEndpoints: vi.fn(),
    invoke: vi.fn(),
    listen: vi.fn(),
    getCommonConfigSnippet: vi.fn(),
    validateCommonConfigSnippet: vi.fn(),
    setCommonConfigSnippet: vi.fn(),
    toast: {
      dismiss: vi.fn(),
      error: vi.fn(),
      success: vi.fn(),
      info: vi.fn(),
      warning: vi.fn(),
    },
  };
});
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: mocks.listen }));
vi.mock("sonner", () => ({ toast: mocks.toast }));
vi.mock("@/lib/api/providers", async (original) => {
  const api = await original<typeof import("@/lib/api/providers")>();
  return {
    providersApi: {
      ...api.providersApi,
      getAll: mocks.getAll,
      getCodexCurrentResolution: mocks.getResolution,
      switch: mocks.switchProvider,
    },
  };
});
vi.mock("@/lib/api/model-fetch", () => ({
  fetchModelsForConfig: mocks.fetchModels,
}));
vi.mock("@/lib/api/settings", () => ({
  settingsApi: {
    getAppConfigPath: async () => "profile-a",
    get: async () => ({}),
  },
}));
vi.mock("@/lib/api", () => ({
  configApi: {
    getCommonConfigSnippet: mocks.getCommonConfigSnippet,
    validateCommonConfigSnippet: mocks.validateCommonConfigSnippet,
    setCommonConfigSnippet: mocks.setCommonConfigSnippet,
  },
}));
vi.mock("@/lib/api/vscode", () => ({
  vscodeApi: { testApiEndpoints: mocks.testEndpoints },
}));
vi.mock("@/lib/query/queries", () => ({
  useSettingsQuery: () => ({ data: {} }),
}));
vi.mock("@/contexts/UpdateContext", () => ({ useUpdate: () => ({}) }));
vi.mock("@/components/WindowControls", () => ({ WindowControls: () => null }));
import ChimeraApp from "@/ChimeraApp";

function provider(
  id: string,
  overrides: Partial<Provider> = {},
  baseUrl: string | null = "https://example.com/v1",
): Provider {
  return {
    id,
    name: id,
    category: "custom",
    settingsConfig: {
      auth: { OPENAI_API_KEY: "dummy-key" },
      config:
        'model = "gpt-a"\nmodel_provider = "custom"\n[model_providers.custom]\nname = "custom"\n' +
        (baseUrl ? `base_url = "${baseUrl}"\n` : "") +
        'wire_api = "responses"',
    },
    ...overrides,
  };
}

type Handler = (payload: Record<string, unknown> | undefined) => unknown;
const idleProcess = { supported: true, installed: false, running: false };
function routeInvoke(overrides: Record<string, Handler> = {}) {
  mocks.invoke.mockImplementation(
    async (command: string, payload?: Record<string, unknown>) => {
      if (command in overrides) return overrides[command](payload);
      if (command === "get_product_capabilities") return { capabilities: [] };
      if (command === "get_codex_install_recovery") return [];
      return idleProcess;
    },
  );
}
const calls = (command: string) =>
  mocks.invoke.mock.calls
    .filter(([name]) => name === command)
    .map(([, payload]) => payload);

function mount() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <ChimeraApp />
    </QueryClientProvider>,
  );
}
async function editAlpha() {
  fireEvent.click(await screen.findByRole("button", { name: "管理线路" }));
  fireEvent.click(
    within(screen.getByRole("dialog", { name: "管理线路" })).getByRole(
      "button",
      { name: "编辑Alpha" },
    ),
  );
  expect(
    await screen.findByRole("heading", { name: "编辑线路", level: 2 }),
  ).toBeVisible();
}
function fillField(name: string, value: string) {
  fireEvent.change(document.querySelector(`[name="${name}"]`)!, {
    target: { value },
  });
}
const saveButton = () => screen.getByRole("button", { name: "保存" });

beforeEach(() => {
  window.localStorage.clear();
  mocks.getAll
    .mockReset()
    .mockResolvedValue({ Alpha: provider("Alpha"), Beta: provider("Beta") });
  mocks.getResolution
    .mockReset()
    .mockResolvedValue({ id: "Alpha", source: "stored" });
  mocks.switchProvider
    .mockReset()
    .mockResolvedValue({ warnings: [], routingChanged: false });
  mocks.fetchModels.mockReset().mockResolvedValue([]);
  mocks.testEndpoints.mockReset().mockResolvedValue([{ latency: null }]);
  mocks.listen.mockReset().mockResolvedValue(() => {});
  mocks.getCommonConfigSnippet.mockReset().mockResolvedValue("");
  mocks.validateCommonConfigSnippet.mockReset().mockResolvedValue(undefined);
  mocks.setCommonConfigSnippet.mockReset().mockResolvedValue(undefined);
  routeInvoke();
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  window.localStorage.clear();
});

describe("keyboard access", () => {
  it("jumps past the sidebar to the page content and keeps hidden controls out of the tab order", async () => {
    mount();
    await screen.findByRole("button", { name: "切换到Beta" });
    const skip = screen.getByRole("link", { name: "跳到主要内容" });
    expect(skip).toHaveAttribute("href", "#chimera-content");
    fireEvent.click(skip);
    const content = document.getElementById("chimera-content");
    expect(content).not.toBeNull();
    expect(content).toHaveFocus();
    // v3 dropped the invisible "检查更新" control: keyboard focus must never
    // land on a button the user cannot see.
    expect(
      screen.queryByRole("button", { name: "检查更新", hidden: true }),
    ).toBeNull();
  });
});

describe("Codex line save path", () => {
  const runningProcess = {
    supported: true,
    installed: true,
    running: true,
    installMode: "standard",
    officialLoginAvailable: true,
  };
  const restarted = {
    wasRunning: true,
    running: true,
    action: "restarted",
    modelUnlockAttempted: false,
    modelUnlockInjected: false,
    modelUnlockModelCount: 0,
  };

  it("offers a confirmed model reload after switching a running Codex to another line", async () => {
    routeInvoke({
      get_codex_process_status: () => runningProcess,
      probe_codex_renderer_unlock: () => ({
        attachable: true,
        injected: true,
        modelCount: 2,
      }),
      restart_codex_for_model_catalog: () => restarted,
    });
    mount();
    fireEvent.click(await screen.findByRole("button", { name: "切换到Beta" }));
    const dialog = await screen.findByRole("alertdialog", {
      name: "重新加载模型列表？",
    });
    expect(mocks.switchProvider).toHaveBeenCalledWith("Beta", "codex");
    expect(dialog).toHaveTextContent("上一条线路的模型");
    expect(dialog).toHaveTextContent("会中断正在进行的任务");
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(0);
    fireEvent.click(within(dialog).getByRole("button", { name: "稍后重启" }));
    expect(screen.getByRole("button", { name: "重启 Codex" })).toBeEnabled();
    expect(screen.getByText("Codex 运行中 · 线路待重新加载")).toBeVisible();
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(0);
  });

  it("shows a catalog mismatch reported by the running renderer even without a new switch", async () => {
    const error =
      "桌面端模型列表尚未与当前线路同步，请完整重启 Codex 以重新加载模型目录。";
    routeInvoke({
      get_codex_process_status: () => runningProcess,
      probe_codex_renderer_unlock: () => ({
        attachable: true,
        injected: false,
        modelCount: 2,
        error,
      }),
    });
    mount();
    expect(await screen.findByTitle(error)).toBeVisible();
    expect(screen.getByRole("button", { name: "重启 Codex" })).toBeEnabled();
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(0);
  });

  it("updates and activates, verifies the catalog, then restarts Codex on request", async () => {
    mocks.fetchModels.mockResolvedValue([
      { id: "gpt-a", ownedBy: null },
      { id: "gpt-b", ownedBy: null },
    ]);
    routeInvoke({
      get_codex_process_status: () => runningProcess,
      probe_codex_renderer_unlock: () => ({
        attachable: true,
        injected: true,
        modelCount: 2,
      }),
      update_and_activate_provider: () => true,
      verify_codex_model_catalog: () => ({
        valid: true,
        defaultModel: "gpt-a",
        modelCount: 2,
        runtimeVerified: true,
      }),
      restart_codex_for_model_catalog: () => restarted,
    });
    mount();
    await editAlpha();
    fillField("provider-name", "Alpha 2");
    fireEvent.click(saveButton());

    const dialog = await screen.findByRole("alertdialog", {
      name: "重新加载模型列表？",
    });
    expect(within(dialog).getByText(/默认模型“gpt-a”已写入/)).toBeVisible();
    const [update] = calls("update_and_activate_provider") as Array<{
      provider: Provider;
      app: string;
      originalId: string;
      clearApiKey: boolean;
    }>;
    expect(update).toMatchObject({
      app: "codex",
      originalId: "Alpha",
      clearApiKey: false,
      expectedInUse: true,
    });
    expect(update.provider).toMatchObject({
      id: "Alpha",
      name: "Alpha 2",
      category: "custom",
      meta: { apiFormat: "openai_responses", apiFormatAutoDetected: true },
      settingsConfig: {
        auth: { OPENAI_API_KEY: "dummy-key" },
        modelCatalog: {
          models: [
            { model: "gpt-a", displayName: "gpt-a" },
            { model: "gpt-b", displayName: "gpt-b" },
          ],
        },
        modelMappings: { models: [] },
      },
    });
    expect(String(update.provider.settingsConfig.config)).toContain(
      'wire_api = "responses"',
    );
    expect(calls("verify_codex_model_catalog")).toEqual([
      {
        expectedModel: "gpt-a",
        expectedModels: [
          { model: "gpt-a", displayName: "gpt-a" },
          { model: "gpt-b", displayName: "gpt-b" },
        ],
      },
    ]);
    const order = mocks.invoke.mock.calls.map(([name]) => name);
    expect(order.indexOf("update_and_activate_provider")).toBeLessThan(
      order.indexOf("verify_codex_model_catalog"),
    );
    expect(mocks.toast.success).toHaveBeenCalledWith("线路与模型目录已保存", {
      description: "已写入 2 个模型，重启 Codex 后生效。",
    });
    expect(
      screen.queryByRole("heading", { name: "编辑线路", level: 2 }),
    ).not.toBeInTheDocument();
    // Saving marks the running Codex as needing a restart.
    expect(screen.getByRole("button", { name: "重启 Codex" })).toBeEnabled();

    fireEvent.click(
      within(dialog).getByRole("button", { name: "立即重启 Codex" }),
    );
    expect(dialog).not.toBeInTheDocument();
    await waitFor(() =>
      expect(mocks.toast.success).toHaveBeenCalledWith("Codex 已重启"),
    );
    expect(calls("restart_codex_for_model_catalog")).toEqual([
      { confirm: true, launchId: expect.any(String) },
    ]);
    expect(screen.getByRole("button", { name: "打开 Codex" })).toBeEnabled();
  });

  async function confirmReload(overrides: Record<string, Handler>) {
    routeInvoke({
      get_codex_process_status: () => runningProcess,
      probe_codex_renderer_unlock: () => ({
        attachable: true,
        injected: true,
        modelCount: 2,
      }),
      ...overrides,
    });
    mount();
    fireEvent.click(await screen.findByRole("button", { name: "切换到Beta" }));
    const dialog = await screen.findByRole("alertdialog", {
      name: "重新加载模型列表？",
    });
    const confirm = within(dialog).getByRole("button", {
      name: "立即重启 Codex",
    });
    fireEvent.click(confirm);
    return { dialog, confirm };
  }

  it("unblocks the page immediately and only accepts this launch's stable-window notice", async () => {
    let finish!: (result: typeof restarted) => void;
    const pending = new Promise<typeof restarted>((resolve) => {
      finish = resolve;
    });
    const { dialog, confirm } = await confirmReload({
      restart_codex_for_model_catalog: () => pending,
    });
    expect(dialog).not.toBeInTheDocument();
    fireEvent.click(confirm);
    const busy = screen.getByRole("button", { name: "正在重启…" });
    expect(busy).toBeDisabled();
    fireEvent.click(busy);
    expect(calls("restart_codex_for_model_catalog")).toEqual([
      { confirm: true, launchId: expect.any(String) },
    ]);
    expect(calls("open_codex_runtime")).toEqual([]);
    const [request] = calls("restart_codex_for_model_catalog");
    const ready = mocks.listen.mock.calls.find(
      ([event]) => event === "codex-runtime-window-ready",
    )![1];
    // A focus poll can still see the old instance. Neither it nor an old
    // completion may clear the active restart.
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
      ready({ payload: "a-different-launch" });
    });
    expect(screen.getByText("正在重启 Codex")).toBeVisible();
    act(() => ready({ payload: request.launchId }));
    expect(screen.getByText("Codex 已打开 · 正在检查模型列表")).toBeVisible();
    expect(screen.getByRole("button", { name: "检查中…" })).toBeDisabled();
    expect(mocks.toast.success).not.toHaveBeenCalledWith("Codex 已重启");
    await act(async () => finish(restarted));
    expect(mocks.toast.success).toHaveBeenCalledWith("Codex 已重启");
    act(() => ready({ payload: request.launchId }));
    expect(screen.getByRole("button", { name: "打开 Codex" })).toBeEnabled();
  });

  it.each(["process", "renderer"])(
    "does not hold a confirmed restart behind a stalled %s refresh",
    async (blocked) => {
      let launched = false;
      let polls = 0;
      let probes = 0;
      const never = new Promise<never>(() => {});
      const { dialog } = await confirmReload({
        get_codex_process_status: () => {
          if (launched) polls += 1;
          return launched && blocked === "process" ? never : runningProcess;
        },
        probe_codex_renderer_unlock: () => {
          if (launched) probes += 1;
          return launched
            ? never
            : { attachable: true, injected: true, modelCount: 2 };
        },
        restart_codex_for_model_catalog: () => {
          launched = true;
          return restarted;
        },
      });
      await waitFor(() =>
        expect(
          screen.getByRole("button", { name: "打开 Codex" }),
        ).toBeEnabled(),
      );
      expect(dialog).not.toBeInTheDocument();
      expect(mocks.toast.success).toHaveBeenCalledWith("Codex 已重启");
      expect(polls).toBe(1);
      expect(probes).toBe(blocked === "renderer" ? 1 : 0);
    },
  );

  it("preserves the retry action and error after a failed confirmed restart", async () => {
    const { dialog } = await confirmReload({
      restart_codex_for_model_catalog: () => {
        throw new Error("未保持运行");
      },
      open_codex_runtime: () => restarted,
    });
    await waitFor(() =>
      expect(mocks.toast.error).toHaveBeenCalledWith("无法自动重启 Codex", {
        id: "codex-launch-error",
        description: expect.stringContaining("未保持运行"),
        duration: Infinity,
      }),
    );
    expect(dialog).not.toBeInTheDocument();
    expect(mocks.toast.success).not.toHaveBeenCalledWith("Codex 已重启");
    expect(mocks.toast.dismiss).not.toHaveBeenCalled();
    const retry = screen.getByRole("button", { name: "重启 Codex" });
    expect(retry).toBeEnabled();
    fireEvent.click(retry);
    await waitFor(() =>
      expect(mocks.toast.success).toHaveBeenCalledWith("Codex 已重启"),
    );
    expect(calls("open_codex_runtime")).toEqual([
      { confirmRestart: false, launchId: expect.any(String) },
    ]);
    expect(mocks.toast.dismiss).toHaveBeenCalledExactlyOnceWith(
      "codex-launch-error",
    );
  });

  it("keeps the launch error when a retry is declined or the process did not survive", async () => {
    mocks.testEndpoints.mockResolvedValue([{ latency: 24 }]);
    const confirm = vi
      .spyOn(window, "confirm")
      .mockReturnValueOnce(false)
      .mockReturnValueOnce(true);
    await confirmReload({
      restart_codex_for_model_catalog: () => ({ ...restarted, running: false }),
      open_codex_runtime: (payload) => {
        if (!payload?.confirmRestart) throw "CONFIRM_RESTART_REQUIRED: running";
        return { ...restarted, running: false };
      },
    });
    await waitFor(() => expect(mocks.toast.error).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole("button", { name: "重启 Codex" }));
    await waitFor(() => expect(confirm).toHaveBeenCalledTimes(1));
    expect(mocks.toast.dismiss).not.toHaveBeenCalled();
    expect(mocks.toast.error).toHaveBeenCalledExactlyOnceWith(
      "无法自动重启 Codex",
      expect.objectContaining({ id: "codex-launch-error" }),
    );
    fireEvent.click(await screen.findByRole("button", { name: "重启 Codex" }));
    await waitFor(() => expect(mocks.toast.error).toHaveBeenCalledTimes(2));
    expect(mocks.toast.error).toHaveBeenLastCalledWith("无法启动 Codex", {
      id: "codex-launch-error",
      description: expect.stringContaining("未保持运行"),
    });
    expect(mocks.toast.dismiss).not.toHaveBeenCalled();
    expect(mocks.toast.success).not.toHaveBeenCalledWith("Codex 已重启");
  });

  it("replaces a stale not-installed status after saving and launching even if the next poll hangs", async () => {
    let launched = false;
    const never = new Promise<never>(() => {});
    routeInvoke({
      get_codex_process_status: () => (launched ? never : idleProcess),
      update_and_activate_provider: () => true,
      verify_codex_model_catalog: () => ({
        valid: true,
        runtimeVerified: true,
      }),
      restart_codex_for_model_catalog: () => {
        launched = true;
        return { ...restarted, wasRunning: false, action: "launched" };
      },
    });
    mount();
    await editAlpha();
    fillField("provider-name", "Alpha new");
    fireEvent.click(saveButton());
    const dialog = await screen.findByRole("alertdialog", {
      name: "重新加载模型列表？",
    });
    fireEvent.click(
      within(dialog).getByRole("button", { name: "立即重启 Codex" }),
    );
    await waitFor(() =>
      expect(mocks.toast.success).toHaveBeenCalledWith("Codex 已启动"),
    );
    expect(screen.getByRole("button", { name: "打开 Codex" })).toBeEnabled();
    expect(screen.queryByText("未检测到 Codex")).not.toBeInTheDocument();
  });

  it("does not acknowledge a tray change as part of an in-flight restart", async () => {
    let finish!: (result: typeof restarted) => void;
    const pending = new Promise<typeof restarted>((resolve) => {
      finish = resolve;
    });
    await confirmReload({ restart_codex_for_model_catalog: () => pending });
    const switched = mocks.listen.mock.calls.find(
      ([name]) => name === "provider-switched",
    )![1];
    await act(async () =>
      switched({ payload: { appType: "codex", providerId: "Alpha" } }),
    );
    await act(async () => finish(restarted));
    expect(mocks.toast.success).not.toHaveBeenCalledWith("Codex 已重启");
    expect(mocks.toast.info).toHaveBeenCalledWith(
      expect.stringContaining("启动期间线路已更改"),
    );
    expect(screen.getByRole("button", { name: "重启 Codex" })).toBeEnabled();
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
  });

  it("reports a slow start without claiming the new catalog loaded", async () => {
    const { dialog } = await confirmReload({
      restart_codex_for_model_catalog: () => ({
        ...restarted,
        startupSlow: true,
        startupNotice: "尚未确认主窗口",
      }),
    });
    await waitFor(() =>
      expect(mocks.toast.warning).toHaveBeenCalledWith("Codex 启动较慢", {
        description: "尚未确认主窗口",
      }),
    );
    expect(dialog).not.toBeInTheDocument();
    expect(mocks.toast.success).not.toHaveBeenCalledWith(
      "Codex 已重新加载模型列表",
    );
    expect(mocks.toast.success).not.toHaveBeenCalledWith("Codex 已重启");
    expect(screen.getByRole("button", { name: "重启 Codex" })).toBeEnabled();
  });

  it("does not clear a subsequent save or discard its confirmation when an older launch finishes", async () => {
    let finish!: (result: typeof restarted) => void;
    const pending = new Promise<typeof restarted>((resolve) => {
      finish = resolve;
    });
    const { dialog } = await confirmReload({
      restart_codex_for_model_catalog: () => pending,
      update_and_activate_provider: () => true,
      verify_codex_model_catalog: () => ({
        valid: true,
        runtimeVerified: true,
      }),
    });
    expect(dialog).not.toBeInTheDocument();
    await editAlpha();
    fillField("provider-name", "Alpha new");
    fireEvent.click(saveButton());
    await waitFor(() =>
      expect(calls("verify_codex_model_catalog")).toHaveLength(1),
    );
    await waitFor(() =>
      expect(
        screen.queryByRole("heading", { name: "编辑线路" }),
      ).not.toBeInTheDocument(),
    );
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    await act(async () => finish(restarted));
    const latest = await screen.findByRole("alertdialog", {
      name: "重新加载模型列表？",
    });
    fireEvent.click(within(latest).getByRole("button", { name: "稍后重启" }));
    expect(screen.getByRole("button", { name: "重启 Codex" })).toBeEnabled();
    expect(mocks.toast.success).not.toHaveBeenCalledWith("Codex 已重启");
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(1);
  });

  it("warns when the runtime cannot confirm the catalog and lets the restart wait", async () => {
    // An unreachable /models endpoint must not block the save.
    mocks.fetchModels.mockRejectedValue(new Error("offline"));
    routeInvoke({
      get_codex_process_status: () => runningProcess,
      update_and_activate_provider: () => true,
      verify_codex_model_catalog: () => ({
        valid: true,
        defaultModel: "gpt-a",
        modelCount: 1,
        runtimeVerified: false,
        runtimeMessage: "运行时探针不可用",
      }),
    });
    mount();
    await editAlpha();
    fireEvent.click(saveButton());

    const dialog = await screen.findByRole("alertdialog", {
      name: "重新加载模型列表？",
    });
    expect(mocks.toast.warning).toHaveBeenCalledWith(
      "线路与模型目录已保存，但未能自动验证实际模型列表",
      {
        description:
          "供应商未返回模型列表，已确保默认模型可用。 运行时探针不可用",
      },
    );
    fireEvent.click(within(dialog).getByRole("button", { name: "稍后重启" }));
    expect(
      screen.queryByRole("alertdialog", { name: "重新加载模型列表？" }),
    ).not.toBeInTheDocument();
    expect(mocks.toast.info).toHaveBeenCalledWith(
      "请稍后彻底退出并重新打开 Codex",
    );
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(0);
    expect(screen.getByRole("button", { name: "重启 Codex" })).toBeEnabled();
  });

  it("keeps edits and shows recovery steps when a custom catalog blocks the save transaction", async () => {
    const conflict =
      'Codex 模型目录配置冲突：C:/Users/me/.codex/config.toml 中的 model_catalog_json = "my-custom-catalog.json" 指向自定义模型目录。请先备份此配置文件并移除顶层 model_catalog_json，再重新保存线路。';
    routeInvoke({
      get_codex_process_status: () => runningProcess,
      update_and_activate_provider: () => {
        throw new Error(conflict);
      },
    });
    mount();
    await editAlpha();
    fillField("provider-name", "Alpha edited");
    fireEvent.click(saveButton());

    const feedback = await screen.findByText(/保存失败，编辑内容已保留/);
    expect(feedback).toHaveTextContent(conflict);
    expect(
      screen.getByRole("heading", { name: "编辑线路", level: 2 }),
    ).toBeVisible();
    expect(document.querySelector('[name="provider-name"]')).toHaveValue(
      "Alpha edited",
    );
    await waitFor(() => expect(saveButton()).toBeEnabled());
    expect(calls("update_and_activate_provider")).toHaveLength(1);
    expect(calls("verify_codex_model_catalog")).toHaveLength(0);
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(0);
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    expect(mocks.toast.success).not.toHaveBeenCalled();
    expect(mocks.toast.error).toHaveBeenCalledWith("保存失败", {
      description: `Error: ${conflict}`,
    });
  });

  // These characterize the single-command save boundary. The backend is
  // mocked: they do not execute or prove Rust merge/rollback semantics.
  async function editCommonConfig(value: string) {
    const button = await screen.findByRole("button", {
      name: "编辑通用配置",
      hidden: true,
    });
    const details = button.closest("details");
    if (details) details.open = true;
    await waitFor(() => expect(button).toBeEnabled());
    fireEvent.click(button);
    fillField("provider-common-config-snippet", value);
  }

  it("rejects invalid common TOML before activating a line and keeps the draft", async () => {
    mocks.validateCommonConfigSnippet.mockRejectedValue(
      new Error("invalid TOML"),
    );
    mount();
    await editAlpha();
    await editCommonConfig("[broken");
    fireEvent.click(saveButton());

    expect(
      await screen.findByText(/通用配置无效，线路尚未保存/),
    ).toHaveTextContent("invalid TOML");
    expect(mocks.validateCommonConfigSnippet).toHaveBeenCalledWith(
      "codex",
      "[broken",
    );
    expect(calls("update_and_activate_provider")).toHaveLength(0);
    expect(mocks.setCommonConfigSnippet).not.toHaveBeenCalled();
    expect(calls("verify_codex_model_catalog")).toHaveLength(0);
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(0);
    expect(
      document.querySelector('[name="provider-common-config-snippet"]'),
    ).toHaveValue("[broken");
    await waitFor(() => expect(saveButton()).toBeEnabled());
  });

  it("sends a corrected common draft with the line and keeps it when the transaction fails", async () => {
    mocks.getCommonConfigSnippet.mockResolvedValue(
      'model_catalog_json = "external-catalog.json"\n',
    );
    mocks.getAll.mockResolvedValue({
      Alpha: provider("Alpha", { meta: { commonConfigEnabled: true } }),
      Beta: provider("Beta"),
    });
    routeInvoke({
      update_and_activate_provider: () => {
        throw new Error("existing common catalog conflicts");
      },
    });
    mount();
    await editAlpha();
    await editCommonConfig("");
    fireEvent.click(saveButton());

    expect(
      await screen.findByText(/保存失败，编辑内容已保留/),
    ).toHaveTextContent("existing common catalog conflicts");
    expect(mocks.validateCommonConfigSnippet).toHaveBeenCalledWith("codex", "");
    expect(calls("update_and_activate_provider")).toHaveLength(1);
    expect(calls("update_and_activate_provider")[0]).toEqual(
      expect.objectContaining({ commonConfigSnippet: "" }),
    );
    expect(mocks.setCommonConfigSnippet).not.toHaveBeenCalled();
    expect(calls("verify_codex_model_catalog")).toHaveLength(0);
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(0);
    expect(
      document.querySelector('[name="provider-common-config-snippet"]'),
    ).toHaveValue("");
    expect(mocks.toast.success).not.toHaveBeenCalled();
    await waitFor(() => expect(saveButton()).toBeEnabled());
  });

  it("keeps both drafts on a transaction failure and retries them in one command", async () => {
    const commonDraft = 'personality = "friendly"\n';
    const events: string[] = [];
    let attempts = 0;
    routeInvoke({
      update_and_activate_provider: () => {
        events.push("provider");
        if (++attempts === 1) throw new Error("common live sync failed");
        return true;
      },
      verify_codex_model_catalog: () => {
        events.push("verify");
        return {
          valid: true,
          defaultModel: "gpt-a",
          modelCount: 1,
          runtimeVerified: true,
        };
      },
    });
    mount();
    await editAlpha();
    await editCommonConfig(commonDraft);
    fireEvent.click(saveButton());

    expect(
      await screen.findByText(/保存失败，编辑内容已保留/),
    ).toHaveTextContent("common live sync failed");
    expect(events).toEqual(["provider"]);
    expect(mocks.setCommonConfigSnippet).not.toHaveBeenCalled();
    expect(
      document.querySelector('[name="provider-common-config-snippet"]'),
    ).toHaveValue(commonDraft);
    expect(calls("verify_codex_model_catalog")).toHaveLength(0);
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(0);
    expect(mocks.toast.success).not.toHaveBeenCalled();
    await waitFor(() => expect(saveButton()).toBeEnabled());

    fireEvent.click(saveButton());
    expect(
      await screen.findByRole("alertdialog", { name: "重新加载模型列表？" }),
    ).toBeVisible();
    expect(events).toEqual(["provider", "provider", "verify"]);
    expect(calls("update_and_activate_provider")).toHaveLength(2);
    for (const call of calls("update_and_activate_provider")) {
      expect(call).toEqual(
        expect.objectContaining({ commonConfigSnippet: commonDraft }),
      );
    }
    expect(calls("add_and_activate_provider")).toHaveLength(0);
    expect(mocks.setCommonConfigSnippet).not.toHaveBeenCalled();
    expect(calls("restart_codex_for_model_catalog")).toHaveLength(0);
  });

  it("removes a conflicting legacy snippet in the same successful apply", async () => {
    mocks.getCommonConfigSnippet.mockResolvedValue(
      'model_catalog_json = "external-catalog.json"\n',
    );
    const events: string[] = [];
    routeInvoke({
      update_and_activate_provider: () => {
        events.push("apply");
        return true;
      },
      verify_codex_model_catalog: () => {
        events.push("verify");
        return {
          valid: true,
          defaultModel: "gpt-a",
          modelCount: 1,
          runtimeVerified: true,
        };
      },
    });
    mount();
    await editAlpha();
    await editCommonConfig("");
    fireEvent.click(saveButton());
    expect(
      await screen.findByRole("alertdialog", { name: "重新加载模型列表？" }),
    ).toBeVisible();
    expect(events).toEqual(["apply", "verify"]);
    expect(calls("update_and_activate_provider")[0]).toEqual(
      expect.objectContaining({ commonConfigSnippet: "" }),
    );
    expect(mocks.setCommonConfigSnippet).not.toHaveBeenCalled();
  });

  it("keeps the editor open after a catalog failure and retries as an update", async () => {
    let verifyAttempts = 0;
    routeInvoke({
      update_and_activate_provider: () => true,
      verify_codex_model_catalog: () => {
        verifyAttempts += 1;
        if (verifyAttempts === 1) throw new Error("catalog mismatch");
        return {
          valid: true,
          defaultModel: "gpt-a",
          modelCount: 1,
          runtimeVerified: true,
        };
      },
    });
    mount();
    await editAlpha();
    fireEvent.click(saveButton());

    expect(
      await screen.findByText(/线路已保存并应用，但模型目录未正确应用/),
    ).toHaveTextContent("请根据错误说明处理后重新保存");
    expect(mocks.toast.error).toHaveBeenCalledWith(
      "线路已保存，但模型目录未正确应用",
      { description: "Error: catalog mismatch" },
    );
    expect(
      screen.getByRole("heading", { name: "编辑线路", level: 2 }),
    ).toBeVisible();
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    await waitFor(() => expect(saveButton()).toBeEnabled());

    fireEvent.click(saveButton());
    expect(
      await screen.findByRole("alertdialog", { name: "重新加载模型列表？" }),
    ).toBeVisible();
    expect(calls("update_and_activate_provider")).toHaveLength(2);
    expect(calls("add_and_activate_provider")).toHaveLength(0);
    // The fetched list from the first attempt is reused for the retry.
    expect(mocks.fetchModels).toHaveBeenCalledTimes(1);
  });
});

describe("Codex 自动审批模型", () => {
  const savedMeta = async () => {
    await waitFor(() =>
      expect(calls("update_and_activate_provider")).toHaveLength(1),
    );
    const [update] = calls("update_and_activate_provider") as Array<{
      provider: Provider;
    }>;
    return update.provider.meta ?? {};
  };
  const verified = () => ({
    valid: true,
    defaultModel: "gpt-a",
    modelCount: 1,
    runtimeVerified: true,
  });

  it("saves the typed model trimmed and routes the line locally", async () => {
    routeInvoke({
      update_and_activate_provider: () => true,
      verify_codex_model_catalog: verified,
    });
    mount();
    await editAlpha();
    const input = screen.getByRole("textbox", { name: "自动审批模型（可选）" });
    expect(input).toHaveValue("");
    expect(screen.queryAllByText(/改写审批模型/)).toHaveLength(0);
    fillField("provider-auto-review-model", "  review-1 ");
    expect(screen.getAllByText(/改写审批模型/).length).toBeGreaterThan(0);
    fireEvent.click(saveButton());
    expect(await savedMeta()).toMatchObject({
      codexAutoReviewModel: "review-1",
    });
  });

  it("leaves the field unset when it is cleared, never an empty string", async () => {
    mocks.getAll.mockResolvedValue({
      Alpha: provider("Alpha", { meta: { codexAutoReviewModel: "old" } }),
      Beta: provider("Beta"),
    });
    routeInvoke({
      update_and_activate_provider: () => true,
      verify_codex_model_catalog: verified,
    });
    mount();
    await editAlpha();
    expect(
      screen.getByRole("textbox", { name: "自动审批模型（可选）" }),
    ).toHaveValue("old");
    fillField("provider-auto-review-model", "   ");
    fireEvent.click(saveButton());
    const meta = await savedMeta();
    expect(meta.codexAutoReviewModel).toBeUndefined();
    expect(JSON.parse(JSON.stringify(meta))).not.toHaveProperty(
      "codexAutoReviewModel",
    );
  });
});

describe("opening Codex", () => {
  // Shared restart scope (CODEX_RESTART_SCOPE) names every window that closes.
  const confirmText =
    "Codex 正在运行，重启后才会使用最新配置。将关闭此安装目录下的所有 Codex 窗口（包括用其他工具打开的实例）并重新启动，未完成的操作会中断。是否继续？";
  function routeRunningCodex(openResult: Record<string, unknown>) {
    routeInvoke({
      get_codex_process_status: () => ({
        supported: true,
        installed: true,
        running: true,
        installMode: "standard",
        officialLoginAvailable: true,
      }),
      probe_codex_renderer_unlock: () => ({
        attachable: true,
        injected: true,
        modelCount: 1,
      }),
      open_codex_runtime: (payload) => {
        if (payload?.confirmRestart !== true)
          throw "CONFIRM_RESTART_REQUIRED: Codex is running";
        return openResult;
      },
    });
  }

  it("asks before restarting a running Codex and retries with confirmation", async () => {
    routeRunningCodex({
      wasRunning: true,
      running: true,
      action: "restarted",
      modelUnlockAttempted: true,
      modelUnlockInjected: false,
      modelUnlockModelCount: 0,
      modelUnlockError: "调试端口未开启",
    });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    mount();
    const open = await screen.findByRole("button", { name: "打开 Codex" });
    await waitFor(() => expect(open).toBeEnabled());
    fireEvent.click(open);

    await waitFor(() =>
      expect(mocks.toast.success).toHaveBeenCalledWith("Codex 已重启"),
    );
    expect(confirm).toHaveBeenCalledExactlyOnceWith(confirmText);
    expect(calls("open_codex_runtime")).toEqual([
      { confirmRestart: false, launchId: expect.any(String) },
      {
        confirmRestart: true,
        launchId: calls("open_codex_runtime")[0].launchId,
      },
    ]);
    expect(mocks.toast.warning).toHaveBeenCalledWith(
      "模型目录已保存；桌面端模型选择器增强未连接",
      { description: "调试端口未开启" },
    );
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "打开 Codex" })).toBeEnabled(),
    );
  });

  it("leaves Codex running when the restart is declined", async () => {
    routeRunningCodex({ wasRunning: true, running: true, action: "restarted" });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    mount();
    const open = await screen.findByRole("button", { name: "打开 Codex" });
    await waitFor(() => expect(open).toBeEnabled());
    fireEvent.click(open);

    await waitFor(() =>
      expect(screen.getByRole("button", { name: "打开 Codex" })).toBeEnabled(),
    );
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(calls("open_codex_runtime")).toEqual([
      { confirmRestart: false, launchId: expect.any(String) },
    ]);
    expect(mocks.toast.success).not.toHaveBeenCalled();
    expect(mocks.toast.error).not.toHaveBeenCalledWith(
      "无法启动 Codex",
      expect.anything(),
    );
  });
});

describe("line editor dialogs", () => {
  it("picks a default model from the fetched list and closes only the picker on Escape", async () => {
    mocks.fetchModels.mockResolvedValue([
      { id: "gpt-a", ownedBy: null },
      { id: "gpt-b", ownedBy: null },
    ]);
    mount();
    await editAlpha();
    fireEvent.click(screen.getByRole("button", { name: "获取模型" }));
    const picker = await screen.findByRole("dialog", { name: "选择模型" });
    // The picker itself shows the count; no toast repeats it.
    expect(within(picker).getByText(/共 2 个/)).toBeVisible();
    expect(mocks.toast.success).not.toHaveBeenCalledWith(
      expect.stringMatching(/已获取/),
      expect.anything(),
    );
    fireEvent.click(within(picker).getByRole("button", { name: /^gpt-b/ }));
    expect(
      screen.queryByRole("dialog", { name: "选择模型" }),
    ).not.toBeInTheDocument();
    expect(document.querySelector('[name="provider-model"]')).toHaveValue(
      "gpt-b",
    );

    // Once fetched, the button reopens the cached list under a new label.
    expect(
      screen.queryByRole("button", { name: "获取模型" }),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "选择模型" }));
    await screen.findByRole("dialog", { name: "选择模型" });
    expect(mocks.fetchModels).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() =>
      expect(
        screen.queryByRole("dialog", { name: "选择模型" }),
      ).not.toBeInTheDocument(),
    );
    expect(
      screen.getByRole("heading", { name: "编辑线路", level: 2 }),
    ).toBeVisible();
    expect(document.querySelector('[name="provider-model"]')).toHaveValue(
      "gpt-b",
    );
  });

  it("asks before discarding unsaved edits", async () => {
    mount();
    await editAlpha();
    fillField("provider-name", "Unsaved name");
    fireEvent.click(screen.getByRole("button", { name: "返回线路" }));
    const confirm = screen.getByRole("alertdialog", {
      name: "放弃未保存的修改？",
    });
    fireEvent.click(within(confirm).getByRole("button", { name: "继续编辑" }));
    expect(
      screen.queryByRole("alertdialog", { name: "放弃未保存的修改？" }),
    ).not.toBeInTheDocument();
    expect(document.querySelector('[name="provider-name"]')).toHaveValue(
      "Unsaved name",
    );

    fireEvent.click(screen.getByRole("button", { name: "返回线路" }));
    fireEvent.click(
      within(
        screen.getByRole("alertdialog", { name: "放弃未保存的修改？" }),
      ).getByRole("button", { name: "放弃修改" }),
    );
    expect(
      screen.queryByRole("heading", { name: "编辑线路", level: 2 }),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("table", { name: "线路切换" })).toBeVisible();
    expect(calls("update_and_activate_provider")).toHaveLength(0);
  });
});

describe("Codex runtime diagnostics", () => {
  it("runs diagnostics from the maintenance drawer and explains each result", async () => {
    routeInvoke({
      diagnose_codex_runtime: () => [
        { name: "installation", result: "pass" },
        { name: "package signature", result: "warn" },
        { name: "launch", result: "fail" },
        { name: "custom probe", result: "warn" },
      ],
    });
    mount();
    fireEvent.click(await screen.findByRole("button", { name: "Codex 管理" }));
    // Codex 管理 loads on demand, like the other pages.
    const drawerTrigger = await screen.findByRole("button", {
      name: "安装方式与更新源",
    });
    await waitFor(() => expect(drawerTrigger).toBeEnabled());
    fireEvent.click(drawerTrigger);
    fireEvent.click(
      within(screen.getByRole("dialog", { name: "安装与维护" })).getByRole(
        "button",
        { name: /^诊断/ },
      ),
    );

    const dialog = await screen.findByRole("dialog", {
      name: "Codex 诊断结果",
    });
    expect(
      screen.queryByRole("dialog", { name: "安装与维护" }),
    ).not.toBeInTheDocument();
    const rows = within(dialog)
      .getAllByRole("article")
      .map((row) => row.textContent);
    expect(rows).toEqual([
      "安装状态本项检查已通过。正常",
      "安装包签名免安装版提取后不再携带可独立验证的安装包签名。已在安装前验证",
      "启动检查建议先修复安装后再次诊断。检查失败",
      "custom probe该项目不影响当前基本使用。需要留意",
    ]);
    fireEvent.click(within(dialog).getByRole("button", { name: "完成" }));
    expect(
      screen.queryByRole("dialog", { name: "Codex 诊断结果" }),
    ).not.toBeInTheDocument();
  });
});

describe("first launch without saved lines", () => {
  beforeEach(() => {
    mocks.getAll.mockResolvedValue({});
    mocks.getResolution.mockResolvedValue({ id: null, source: "none" });
  });

  it("lets the user postpone setup and still reach the app", async () => {
    mount();
    expect(
      await screen.findByRole("heading", {
        name: "欢迎使用 Chimera++",
        level: 1,
      }),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "设置" }),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "稍后配置" }));
    expect(screen.getByRole("button", { name: "设置" })).toBeVisible();
    expect(
      screen.getByRole("heading", { name: "开始配置你的 Codex", level: 2 }),
    ).toBeVisible();
    expect(
      screen.queryByRole("heading", { name: "欢迎使用 Chimera++", level: 1 }),
    ).not.toBeInTheDocument();
  });

  it("opens the first-line editor from the setup screen", async () => {
    mount();
    fireEvent.click(
      await screen.findByRole("button", { name: "开始配置第一条线路" }),
    );
    expect(
      await screen.findByRole("region", { name: "新建线路" }),
    ).toBeVisible();
    expect(document.querySelector('[name="provider-name"]')).toHaveValue(
      "默认线路",
    );
  });
});

describe("activity history", () => {
  it("persists operation records per profile and keeps earlier entries", async () => {
    const key = activityStorageKey("profile-a");
    const earlier = {
      id: "earlier",
      timestamp: 1000,
      provider: "Alpha",
      action: "连接测试",
      result: "success",
    };
    window.localStorage.setItem(key, JSON.stringify([earlier]));
    mount();
    await screen.findByRole("button", { name: /^Alpha，.*当前线路/ });
    // Let the profile key resolve before the first new record is written.
    await act(async () => {});
    fireEvent.click(screen.getByRole("button", { name: "切换到Beta" }));
    await waitFor(() =>
      expect(mocks.toast.success).toHaveBeenCalledWith("已应用到 Codex", {
        description: undefined,
      }),
    );

    const stored = JSON.parse(window.localStorage.getItem(key) ?? "[]");
    expect(stored[0]).toMatchObject({
      provider: "Beta",
      action: "切换线路",
      result: "success",
      detail: "配置已写入 Codex",
    });
    expect(stored.at(-1)).toEqual(earlier);
    // Never written to a profile-independent key.
    const storedKeys = Array.from(
      { length: window.localStorage.length },
      (_, index) => window.localStorage.key(index),
    );
    expect(storedKeys).toEqual([key]);
  });
});

describe("command palette", () => {
  it("speed-tests every saved line in list order", async () => {
    // One batched probe of every saved address, results shown per row in the
    // line table. Lines without an address (official, bare) are not probed at
    // invented URLs, and the current line's signboard is not overwritten.
    mocks.getAll.mockResolvedValue({
      Alpha: provider("Alpha"),
      Official: provider("Official", { category: "official" }, null),
      Bare: provider("Bare", {}, null),
      Beta: provider("Beta", {}, "https://beta.example/v1"),
    });
    mount();
    await screen.findByRole("button", { name: /^Alpha，.*当前线路/ });
    await waitFor(() => expect(mocks.testEndpoints).toHaveBeenCalledTimes(1));
    mocks.testEndpoints.mockClear();
    mocks.testEndpoints.mockResolvedValue([
      { url: "https://example.com/v1", latency: 120 },
      { url: "https://beta.example/v1", latency: 340 },
    ]);

    fireEvent.keyDown(window, { key: "k", ctrlKey: true });
    fireEvent.click(await screen.findByText("测速全部线路"));

    await waitFor(() => expect(mocks.testEndpoints).toHaveBeenCalledTimes(1));
    expect(mocks.testEndpoints.mock.calls).toEqual([
      [
        ["https://example.com/v1", "https://beta.example/v1"],
        { timeoutSecs: 12 },
      ],
    ]);
    const table = screen.getByRole("table", { name: "线路切换" });
    expect(await within(table).findByText("340 ms")).toBeVisible();
    expect(within(table).getByText("120 ms")).toBeVisible();
    expect(screen.queryByText("测速全部线路")).not.toBeInTheDocument();
  });
});
