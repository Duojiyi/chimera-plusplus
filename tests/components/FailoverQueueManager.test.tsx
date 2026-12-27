import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { toast } from "sonner";
import { AutoFailoverConfigPanel } from "@/components/proxy/AutoFailoverConfigPanel";
import type { AppProxyConfig } from "@/types/proxy";
import { FailoverQueueManager } from "@/components/proxy/FailoverQueueManager";

vi.mock("sonner", () => ({ toast: { success: vi.fn(), error: vi.fn() } }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));

function mount(disabled = false) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  render(
    <QueryClientProvider client={client}>
      <FailoverQueueManager appType="codex" disabled={disabled} />
    </QueryClientProvider>,
  );
}

function reply(getFlag: () => unknown, rows: unknown[] = []) {
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "get_auto_failover_enabled") return getFlag();
    if (command === "get_failover_queue") return rows;
    if (command === "get_available_providers_for_failover") return [];
    throw new Error("Unexpected write: " + command);
  });
}

beforeEach(() => {
  vi.resetAllMocks();
});

it("does not invite edits to an empty read-only queue", async () => {
  reply(() => false);
  mount(true);
  expect(
    await screen.findByText("proxy.failoverQueue.emptyReadOnly"),
  ).toBeVisible();
  expect(screen.queryByText("proxy.failoverQueue.empty")).toBeNull();
  expect(screen.getByRole("switch")).toBeDisabled();
  expect(screen.queryByRole("combobox")).toBeNull();
});

it("does not treat a pending flag as off or permit removing the only active line", async () => {
  let finish!: (value: boolean) => void;
  const flag = new Promise<boolean>((resolve) => {
    finish = resolve;
  });
  reply(() => flag, [{ providerId: "a", providerName: "Alpha" }]);
  mount();
  await waitFor(() =>
    expect(invoke).toHaveBeenCalledWith("get_failover_queue", {
      appType: "codex",
    }),
  );
  expect(await screen.findByRole("status")).toHaveTextContent("common.loading");
  expect(screen.queryByRole("switch")).not.toBeInTheDocument();
  finish(true);
  expect(await screen.findByRole("switch")).toBeChecked();
  expect(screen.getByText("proxy.failoverQueue.lastRequired")).toBeVisible();
  expect(screen.getByRole("button", { name: "common.delete" })).toBeDisabled();
});

it("offers a read retry instead of a false off switch on an unavailable flag", async () => {
  let failing = true;
  reply(() => {
    if (failing) throw new Error("state unavailable");
    return true;
  });
  mount();
  const retry = await screen.findByRole("button", { name: "common.refresh" });
  expect(screen.queryByRole("switch")).toBeNull();
  failing = false;
  fireEvent.click(retry);
  expect(await screen.findByRole("switch")).toBeChecked();
  expect(
    vi.mocked(invoke).mock.calls.every(([name]) => name.startsWith("get_")),
  ).toBe(true);
});

function mountParameters(failSave = false) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  let config: AppProxyConfig = {
    appType: "codex",
    enabled: true,
    autoFailoverEnabled: false,
    maxRetries: 2,
    streamingFirstByteTimeout: 45,
    streamingIdleTimeout: 50,
    nonStreamingTimeout: 600,
    circuitFailureThreshold: 5,
    circuitSuccessThreshold: 2,
    circuitTimeoutSeconds: 60,
    circuitErrorRateThreshold: 0.5,
    circuitMinRequests: 10,
  };
  vi.mocked(invoke).mockImplementation(async (command, payload) => {
    if (command === "get_proxy_config_for_app") return config;
    if (command === "update_proxy_config_for_app") {
      if (failSave) throw new Error("write refused");
      config = (payload as { config: AppProxyConfig }).config;
      return;
    }
    throw new Error("Unexpected command: " + command);
  });
  render(
    <QueryClientProvider client={client}>
      <AutoFailoverConfigPanel appType="codex" />
    </QueryClientProvider>,
  );
  return () => {
    config = {
      ...config,
      autoFailoverEnabled: true,
      streamingFirstByteTimeout: 67,
    };
    client.setQueryData(["appProxyConfig", "codex"], config);
  };
}

async function editRetries() {
  const input = await screen.findByLabelText("proxy.autoFailover.maxRetries");
  await waitFor(() => expect(input).toHaveValue(2));
  fireEvent.change(input, { target: { value: "6" } });
  return input;
}

it("keeps edited threshold fields on a flag refresh but uses the latest other settings", async () => {
  const refresh = mountParameters();
  const input = await editRetries();
  act(() => refresh());
  await waitFor(() =>
    expect(
      screen.getByLabelText("proxy.autoFailover.streamingFirstByte"),
    ).toHaveValue(67),
  );
  expect(input).toHaveValue(6);
  fireEvent.click(screen.getByRole("button", { name: "common.save" }));
  await waitFor(() =>
    expect(invoke).toHaveBeenCalledWith("update_proxy_config_for_app", {
      config: expect.objectContaining({
        maxRetries: 6,
        autoFailoverEnabled: true,
        streamingFirstByteTimeout: 67,
      }),
    }),
  );
  expect(toast.success).toHaveBeenCalledTimes(1);
});

it.each([true, false])(
  "reports a parameter save only once and retains failed edits (failure=%s)",
  async (fail) => {
    mountParameters(fail);
    const input = await editRetries();
    const save = screen.getByRole("button", { name: "common.save" });
    fireEvent.click(save);
    const notification = fail ? toast.error : toast.success;
    await waitFor(() => expect(notification).toHaveBeenCalled());
    await waitFor(() => expect(input).toBeEnabled());
    expect(notification).toHaveBeenCalledTimes(1);
    expect(input).toHaveValue(6);
    if (fail) {
      fireEvent.click(screen.getByRole("button", { name: "common.reset" }));
      expect(input).toHaveValue(2);
    }
  },
);
