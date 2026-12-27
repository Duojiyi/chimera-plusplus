import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import {
  OutboundProxyPanel,
  FailoverSettingsPanel,
} from "@/components/settings/AdvancedConnectionPanels";
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));
vi.mock("@/components/proxy/FailoverQueueManager", () => ({
  FailoverQueueManager: ({
    appType,
    disabled,
  }: {
    appType: string;
    disabled: boolean;
  }) => <button disabled={disabled}>queue {appType}</button>,
}));
vi.mock("@/components/proxy/AutoFailoverConfigPanel", () => ({
  AutoFailoverConfigPanel: ({
    appType,
    disabled,
  }: {
    appType: string;
    disabled: boolean;
  }) => <button disabled={disabled}>threshold {appType}</button>,
}));
function mount(child: React.ReactNode) {
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      {child}
    </QueryClientProvider>,
  );
}
beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "get_global_proxy_url") return null;
    if (command === "get_settings") return { codexAllowDirectFallback: false };
    if (command === "get_proxy_status") return { running: false };
    if (command === "get_proxy_takeover_status")
      return { codex: false, claude: false, gemini: false };
    if (command === "test_proxy_url")
      return { success: true, latencyMs: 5, error: null };
    return undefined;
  });
});
it("only reads proxy preferences on mount; tests and saves through real command adapters only on click", async () => {
  mount(<OutboundProxyPanel />);
  const input = await screen.findByPlaceholderText(
    "http://127.0.0.1:7890 / socks5://127.0.0.1:1080",
  );
  expect(
    vi
      .mocked(invoke)
      .mock.calls.every(([command]) =>
        ["get_global_proxy_url", "get_settings"].includes(command),
      ),
  ).toBe(true);
  fireEvent.change(input, { target: { value: "socks5://127.0.0.1:1080" } });
  fireEvent.click(screen.getByTitle("settings.globalProxy.test"));
  await waitFor(() =>
    expect(invoke).toHaveBeenCalledWith("test_proxy_url", {
      url: "socks5://127.0.0.1:1080",
    }),
  );
  fireEvent.click(screen.getByRole("button", { name: "common.save" }));
  await waitFor(() =>
    expect(invoke).toHaveBeenCalledWith("set_global_proxy_url", {
      url: "socks5://127.0.0.1:1080",
    }),
  );
  expect(invoke).not.toHaveBeenCalledWith("start_proxy_server");
});
it("requires an explicit opt-in before saving direct Codex updates", async () => {
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "get_global_proxy_url") return null;
    if (command === "get_settings") return {};
    if (command === "patch_preferences")
      return { codexAllowDirectFallback: true };
    return undefined;
  });
  mount(<OutboundProxyPanel />);
  const optIn = await screen.findByRole("checkbox", {
    name: "settings.codexUpdateDirectFallback",
  });
  expect(optIn).not.toBeChecked();
  expect(invoke).not.toHaveBeenCalledWith(
    "patch_preferences",
    expect.anything(),
  );
  fireEvent.click(optIn);
  await waitFor(() => expect(optIn).toBeChecked());
  expect(invoke).toHaveBeenCalledWith("patch_preferences", {
    patch: { codexAllowDirectFallback: true },
  });
});

it("does not render editable global settings after a read error", async () => {
  vi.mocked(invoke).mockRejectedValue(new Error("failed"));
  mount(<OutboundProxyPanel />);
  expect(await screen.findByRole("alert")).toHaveTextContent(
    "读取全局代理失败",
  );
  expect(
    screen.queryByRole("button", { name: "common.save" }),
  ).not.toBeInTheDocument();
});
it("keeps failover disabled without running takeover, only reads status and isolates tools", async () => {
  mount(<FailoverSettingsPanel />);
  await waitFor(() =>
    expect(invoke).toHaveBeenCalledWith("get_proxy_takeover_status"),
  );
  expect(screen.getByRole("button", { name: "queue codex" })).toBeDisabled();
  expect(
    vi
      .mocked(invoke)
      .mock.calls.every(
        ([command]) =>
          command === "get_proxy_status" ||
          command === "get_proxy_takeover_status",
      ),
  ).toBe(true);
  fireEvent.change(screen.getByLabelText("故障转移工具"), {
    target: { value: "gemini" },
  });
  expect(
    screen.queryByRole("button", { name: "queue codex" }),
  ).not.toBeInTheDocument();
  const summary = screen.getByText("重试、超时与熔断参数");
  expect(summary.closest("details")).not.toHaveAttribute("open");
  fireEvent.click(summary);
  expect(
    screen.getByRole("button", { name: "threshold gemini" }),
  ).toBeDisabled();
});
it("shows the actionable reason for read-only mode without sending direct users to a nonexistent switch", async () => {
  mount(<FailoverSettingsPanel />);
  const status = await screen.findByText(/本地代理未运行/);
  expect(status).toHaveTextContent("直连线路无需开启");
  expect(status).toHaveTextContent("只读");
  expect(screen.queryByText(/状态读取失败/)).not.toBeInTheDocument();
  fireEvent.change(screen.getByLabelText("故障转移工具"), {
    target: { value: "claude" },
  });
  expect(screen.getByRole("status")).toHaveTextContent("Claude Code");
  expect(screen.getByRole("status")).not.toHaveTextContent("「线路」");
  fireEvent.click(screen.getByText("重试、超时与熔断参数"));
  expect(
    screen.getByRole("button", { name: "threshold claude" }),
  ).toBeDisabled();
});

it("reports status read failures separately and allows a refresh without enabling anything", async () => {
  let failed = true;
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "get_proxy_status") return { running: true };
    if (failed) throw new Error("temporary");
    return { codex: true };
  });
  mount(<FailoverSettingsPanel />);
  expect(await screen.findByRole("alert")).toHaveTextContent(
    "无法读取代理状态",
  );
  expect(screen.getByRole("button", { name: "queue codex" })).toBeDisabled();
  failed = false;
  fireEvent.click(screen.getByRole("button", { name: "刷新代理状态" }));
  await waitFor(() =>
    expect(screen.getByRole("button", { name: "queue codex" })).toBeEnabled(),
  );
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(
    new Set(vi.mocked(invoke).mock.calls.map(([command]) => command)),
  ).toEqual(new Set(["get_proxy_status", "get_proxy_takeover_status"]));
});

it("holds editing while a fresh takeover check supersedes cached status", async () => {
  let complete!: (value: { codex: boolean }) => void;
  const next = new Promise<{ codex: boolean }>((resolve) => {
    complete = resolve;
  });
  let refresh = false;
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "get_proxy_status") return { running: true };
    return refresh ? next : { codex: true };
  });
  mount(<FailoverSettingsPanel />);
  const queue = screen.getByRole("button", { name: "queue codex" });
  await waitFor(() => expect(queue).toBeEnabled());
  const refreshButton = screen.getByRole("button", { name: "刷新代理状态" });
  refresh = true;
  fireEvent.click(refreshButton);
  await waitFor(() => expect(queue).toBeDisabled());
  expect(refreshButton).toBeDisabled();
  expect(screen.getByRole("status")).toHaveTextContent("正在读取代理状态");
  complete({ codex: false });
  await waitFor(() => expect(refreshButton).toBeEnabled());
  expect(screen.getByRole("status")).toHaveTextContent("Codex 未使用本地代理");
  expect(screen.getByRole("status")).not.toHaveTextContent("未运行");
  expect(queue).toBeDisabled();
});

it("enables existing queue and threshold management only for a running taken-over tool", async () => {
  vi.mocked(invoke).mockImplementation(async (command) =>
    command === "get_proxy_status"
      ? { running: true }
      : { codex: true, gemini: false },
  );
  mount(<FailoverSettingsPanel />);
  await waitFor(() =>
    expect(screen.getByRole("button", { name: "queue codex" })).toBeEnabled(),
  );
  fireEvent.change(screen.getByLabelText("故障转移工具"), {
    target: { value: "gemini" },
  });
  expect(screen.getByRole("button", { name: "queue gemini" })).toBeDisabled();
});
