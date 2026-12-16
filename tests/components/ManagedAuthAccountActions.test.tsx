import { CodexOAuthSection } from "@/components/providers/forms/CodexOAuthSection";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import { ClaudeDesktopProviderForm } from "@/components/providers/forms/ClaudeDesktopProviderForm";
import { CopilotAuthSection } from "@/components/providers/forms/CopilotAuthSection";
import { XaiOAuthSection } from "@/components/providers/forms/XaiOAuthSection";
import type { ManagedAuthProvider, ManagedAuthStatus } from "@/lib/api/auth";

const api = vi.hoisted(() => ({
  authGetStatus: vi.fn(),
  authRemoveAccount: vi.fn(),
  authLogout: vi.fn(),
  authSetDefaultAccount: vi.fn(),
  authStartLogin: vi.fn(),
}));
vi.mock("@/lib/api/auth", () => api);

const routes = [
  ["github_copilot", CopilotAuthSection],
  ["xai_oauth", XaiOAuthSection],
] as const;

const status = (provider: ManagedAuthProvider): ManagedAuthStatus => ({
  provider,
  authenticated: true,
  default_account_id: "b",
  accounts: ["a", "b"].map((id) => ({
    id,
    provider,
    login: `Account ${id}`,
    avatar_url: null,
    authenticated_at: 1,
    is_default: id === "b",
    github_domain: "github.com",
    requires_reauth: false,
  })),
});
function deferred() {
  let resolve!: () => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}
describe.each(routes)("%s account removals", (provider, Section) => {
  function setup(seed = true) {
    const current = status(provider);
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    api.authGetStatus.mockReset();
    if (seed) api.authGetStatus.mockResolvedValue(current);
    else api.authGetStatus.mockRejectedValue(new Error("private status error"));
    api.authSetDefaultAccount.mockReset();
    api.authStartLogin.mockReset();
    api.authRemoveAccount.mockReset();
    api.authLogout.mockReset();
    const onSave = vi.fn();
    function Draft() {
      const [selected, setSelected] = useState<string | null>("a");
      return (
        <>
          <Section selectedAccountId={selected} onAccountSelect={setSelected} />
          <button onClick={() => setSelected("b")}>Select b externally</button>
          <button onClick={() => onSave(selected)}>Read draft binding</button>
        </>
      );
    }
    if (seed) client.setQueryData(["managed-auth-status", provider], current);
    render(
      <QueryClientProvider client={client}>
        <Draft />
      </QueryClientProvider>,
    );
    return { client, onSave };
  }
  async function confirmOne() {
    fireEvent.click(screen.getByRole("button", { name: "移除账号 Account a" }));
    const dialog = await screen.findByRole("dialog", {
      name: "移除账号 Account a？",
    });
    expect(api.authRemoveAccount).not.toHaveBeenCalled();
    fireEvent.click(within(dialog).getByRole("button", { name: "确认移除" }));
    await waitFor(() =>
      expect(api.authRemoveAccount).toHaveBeenCalledExactlyOnceWith(
        provider,
        "a",
      ),
    );
  }
  it("does not clear the draft on failure and visibly explains the result", async () => {
    const { onSave } = setup();
    const removal = deferred();
    api.authRemoveAccount.mockReturnValue(removal.promise);
    await confirmOne();
    await act(async () => {
      removal.reject(new Error("failed"));
    });
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "当前线路的选择未更改",
    );
    expect(
      screen.getByRole("combobox", { name: "此线路的账号" }),
    ).toHaveTextContent("Account a");
    fireEvent.click(screen.getByRole("button", { name: "Read draft binding" }));
    expect(onSave).toHaveBeenCalledExactlyOnceWith("a");
  });

  it("keeps login and removal failures separate", async () => {
    setup();
    api.authStartLogin.mockRejectedValue(new Error("initial login failure"));
    fireEvent.click(
      screen.getByRole("button", { name: /添加其他账号|添加账号或重新登录/ }),
    );
    expect(await screen.findByText("initial login failure")).toBeVisible();
    api.authRemoveAccount.mockRejectedValue(
      new Error("private removal failure"),
    );
    await confirmOne();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "当前线路的选择未更改",
    );
    expect(screen.getByText("initial login failure")).toBeVisible();
    expect(
      screen.queryByText("private removal failure"),
    ).not.toBeInTheDocument();
  });

  it("keeps a missing explicit selection after success, even if status refresh fails", async () => {
    const { onSave, client } = setup();
    const removal = deferred();
    api.authRemoveAccount.mockReturnValue(removal.promise);
    await confirmOne();
    api.authGetStatus.mockRejectedValue(new Error("offline"));
    await act(async () => {
      removal.resolve();
    });
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "此线路的账号" }),
      ).toHaveTextContent("原绑定账号待确认"),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "账号变更已保存",
    );
    expect(
      client
        .getQueryData<ManagedAuthStatus>(["managed-auth-status", provider])
        ?.accounts.map((account) => account.id),
    ).toEqual(["b"]);
    fireEvent.click(screen.getByRole("button", { name: "Read draft binding" }));
    expect(onSave).toHaveBeenCalledExactlyOnceWith("a");
  });

  it("preserves an unverified draft when the first status read fails, and retries only status", async () => {
    const { onSave } = setup(false);
    const notice = await screen.findByRole("alert");
    expect(notice).toHaveTextContent("无法读取最新账号状态");
    expect(screen.getByText("账号状态待确认")).toBeVisible();
    expect(screen.queryByText("未认证")).toBeNull();
    expect(notice).not.toHaveTextContent("private status error");
    const binding = screen.getByRole("combobox", { name: "此线路的账号" });
    expect(binding).toHaveTextContent("原绑定账号待确认");
    expect(binding).not.toHaveAttribute("aria-invalid");
    api.authGetStatus.mockResolvedValue(status(provider));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "刷新账号状态" }));
    });
    await waitFor(() => expect(binding).toHaveTextContent("Account a"));
    expect(api.authRemoveAccount).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Read draft binding" }));
    expect(onSave).toHaveBeenCalledExactlyOnceWith("a");
  });

  it("withholds the old default after acknowledged change and failed readback", async () => {
    setup();
    api.authSetDefaultAccount.mockResolvedValue(undefined);
    api.authGetStatus.mockRejectedValue(new Error("private readback error"));
    fireEvent.click(screen.getByRole("button", { name: "设为全局默认" }));
    const notice = await screen.findByRole("alert");
    expect(notice).toHaveTextContent("账号变更已保存");
    expect(notice).not.toHaveTextContent("private readback error");
    expect(screen.getByText(/上次列表：2 个账号，状态待确认/)).not.toHaveClass(
      "bg-green-500",
    );
    expect(
      screen.queryByText("全局默认", { exact: true }),
    ).not.toBeInTheDocument();
    const newStatus = status(provider);
    api.authGetStatus.mockResolvedValue({
      ...newStatus,
      default_account_id: "a",
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "刷新账号状态" }));
    });
    await waitFor(() =>
      expect(
        screen.getByText("全局默认", { exact: true }).parentElement,
      ).toHaveTextContent("Account a"),
    );
    expect(api.authSetDefaultAccount).toHaveBeenCalledExactlyOnceWith(
      provider,
      "a",
    );
  });

  it("does not replace a newer selection when the asynchronous removal finishes", async () => {
    const { onSave } = setup();
    const removal = deferred();
    api.authRemoveAccount.mockReturnValue(removal.promise);
    await confirmOne();
    fireEvent.click(screen.getByText("Select b externally"));
    const next = status(provider);
    api.authGetStatus.mockResolvedValue({
      ...next,
      accounts: next.accounts.slice(1),
    });
    await act(async () => {
      removal.resolve();
    });
    expect(
      screen.getByRole("combobox", { name: "此线路的账号" }),
    ).toHaveTextContent("Account b");
    fireEvent.click(screen.getByRole("button", { name: "Read draft binding" }));
    expect(onSave).toHaveBeenCalledExactlyOnceWith("b");
  });

  it("preserves actual saved provider account ID after failure and refuses save after removal", async () => {
    const initial = status(provider);
    api.authGetStatus.mockReset().mockResolvedValue(initial);
    api.authRemoveAccount
      .mockReset()
      .mockRejectedValueOnce(new Error("failed"));
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    client.setQueryData(["managed-auth-status", provider], initial);
    const submit = vi.fn();
    render(
      <QueryClientProvider client={client}>
        <ClaudeDesktopProviderForm
          submitLabel="保存"
          onSubmit={submit}
          onCancel={vi.fn()}
          initialData={{
            name: "Managed provider",
            settingsConfig: { env: {} },
            meta: {
              providerType: provider,
              claudeDesktopMode: "proxy",
              authBinding: {
                source: "managed_account",
                authProvider: provider,
                accountId: "a",
              },
              claudeDesktopModelRoutes: {
                "claude-sonnet-5": { model: "model" },
              },
            },
          }}
        />
      </QueryClientProvider>,
    );
    await confirmOne();
    expect(await screen.findByRole("alert")).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(submit).toHaveBeenCalledTimes(1));
    expect(submit.mock.calls[0][0].meta.authBinding.accountId).toBe("a");
    submit.mockClear();
    api.authRemoveAccount.mockClear().mockResolvedValue(undefined);
    api.authGetStatus.mockResolvedValue({
      ...initial,
      accounts: initial.accounts.slice(1),
    });
    await confirmOne();
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "此线路的账号" }),
      ).toHaveTextContent("原绑定账号已不可用"),
    );
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "保存" }));
    });
    expect(submit).not.toHaveBeenCalled();
  });

  it("confirms remove-all separately and leaves the explicit binding requiring a choice", async () => {
    const { onSave } = setup();
    fireEvent.click(
      screen.getByRole("button", { name: /注销所有账号|移除所有 xAI 账号/ }),
    );
    const dialog = await screen.findByRole("dialog", {
      name: "移除此认证方式的所有账号？",
    });
    expect(api.authLogout).not.toHaveBeenCalled();
    api.authLogout.mockResolvedValue(undefined);
    api.authGetStatus.mockResolvedValue({
      provider,
      authenticated: false,
      default_account_id: null,
      accounts: [],
    });
    fireEvent.click(within(dialog).getByRole("button", { name: "确认移除" }));
    await waitFor(() =>
      expect(api.authLogout).toHaveBeenCalledExactlyOnceWith(provider),
    );
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "此线路的账号" }),
      ).toHaveTextContent("原绑定账号已不可用"),
    );
    fireEvent.click(screen.getByRole("button", { name: "Read draft binding" }));
    expect(onSave).toHaveBeenCalledExactlyOnceWith("a");
  });
});

it("keeps Codex OAuth binding when the account removal fails", async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const data = status("codex_oauth");
  client.setQueryData(["managed-auth-status", "codex_oauth"], data);
  api.authGetStatus.mockResolvedValue(data);
  api.authRemoveAccount.mockRejectedValue(new Error("private removal"));
  const select = vi.fn();
  render(
    <QueryClientProvider client={client}>
      <CodexOAuthSection selectedAccountId="a" onAccountSelect={select} />
    </QueryClientProvider>,
  );
  fireEvent.click(screen.getByRole("button", { name: "移除账号 Account a" }));
  fireEvent.click(await screen.findByRole("button", { name: "确认移除" }));
  expect(await screen.findByRole("alert")).toHaveTextContent(
    "当前线路的选择未更改",
  );
  expect(select).not.toHaveBeenCalled();
});

it("hides the Codex default while updating and after a failed readback", async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const data = status("codex_oauth");
  client.setQueryData(["managed-auth-status", "codex_oauth"], data);
  api.authGetStatus.mockResolvedValue(data);
  const change = deferred();
  api.authSetDefaultAccount.mockReset().mockReturnValue(change.promise);
  render(
    <QueryClientProvider client={client}>
      <CodexOAuthSection selectedAccountId="a" />
    </QueryClientProvider>,
  );
  expect(screen.getByText("全局默认")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "设为全局默认" }));
  await waitFor(() =>
    expect(api.authSetDefaultAccount).toHaveBeenCalledExactlyOnceWith(
      "codex_oauth",
      "a",
    ),
  );
  expect(screen.queryByText("全局默认")).toBeNull();
  api.authGetStatus.mockRejectedValue(new Error("private readback"));
  await act(async () => {
    change.resolve();
    await change.promise;
  });
  expect(await screen.findByRole("alert")).toHaveTextContent("账号变更已保存");
  expect(screen.queryByText("全局默认")).toBeNull();
});
