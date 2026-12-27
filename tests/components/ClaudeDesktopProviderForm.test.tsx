import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import type { ComponentProps } from "react";
import { describe, expect, it, vi } from "vitest";
import { ClaudeDesktopProviderForm } from "@/components/providers/forms/ClaudeDesktopProviderForm";
import { createTestQueryClient } from "../utils/testQueryClient";
import { fetchModelsForConfig } from "@/lib/api/model-fetch";

vi.mock("@/lib/api/model-fetch", () => ({
  fetchModelsForConfig: vi.fn().mockResolvedValue([]),
  showFetchModelsError: vi.fn(),
}));

vi.mock("@/lib/api/providers", () => ({
  providersApi: {
    getClaudeDesktopDefaultRoutes: () => Promise.resolve([]),
  },
}));

function renderForm(
  initialData: ComponentProps<typeof ClaudeDesktopProviderForm>["initialData"],
  onSubmit = vi.fn(),
  onDirtyChange = vi.fn(),
) {
  const queryClient = createTestQueryClient();
  const view = render(
    <QueryClientProvider client={queryClient}>
      <ClaudeDesktopProviderForm
        submitLabel="保存"
        onSubmit={onSubmit}
        onDirtyChange={onDirtyChange}
        onCancel={vi.fn()}
        initialData={initialData}
      />
    </QueryClientProvider>,
  );
  return { ...view, onSubmit, onDirtyChange };
}

describe("ClaudeDesktopProviderForm", () => {
  it("uses the same imported address as the Desktop table and saves edits to the native field", async () => {
    const { onSubmit } = renderForm({
      name: "Imported",
      settingsConfig: {
        base_url: "https://imported.example/v1",
        env: { ANTHROPIC_AUTH_TOKEN: "fixture-key" },
      },
      meta: { claudeDesktopMode: "direct" },
    });
    const input = screen.getByDisplayValue("https://imported.example/v1");
    fireEvent.change(input, {
      target: { value: "https://updated.example/v1" },
    });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    const settings = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
    expect(settings.env.ANTHROPIC_BASE_URL).toBe("https://updated.example/v1");
  });

  it("marks model mapping changes as unsaved", () => {
    const { onDirtyChange } = renderForm(undefined);
    expect(onDirtyChange).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("switch", { name: "需要模型映射" }));
    expect(onDirtyChange).toHaveBeenCalled();
  });
  it("prefills the Chimera template for new routes", () => {
    renderForm(undefined);
    expect(
      screen.getByDisplayValue("https://api.chimerahub.org/v1"),
    ).toBeVisible();
    // Every editor pre-fills the same name for a new line.
    expect(screen.getByDisplayValue("新线路")).toBeVisible();
    expect(screen.getByRole("switch", { name: "需要模型映射" })).toBeChecked();
  });
  it.each(["github_copilot", "codex_oauth", "xai_oauth"])(
    "托管 OAuth %s 即使旧数据是 direct 也强制开启模型映射",
    (providerType) => {
      renderForm({
        name: "Managed OAuth Provider",
        category: "third_party",
        settingsConfig: {
          env: {
            ANTHROPIC_BASE_URL: "https://api.example.com",
          },
        },
        meta: {
          providerType,
          claudeDesktopMode: "direct",
          apiFormat: "anthropic",
          claudeDesktopModelRoutes: {
            "claude-sonnet-5": { model: "upstream-model" },
          },
        },
      });

      const modelMappingToggle = screen.getByRole("switch", {
        name: "需要模型映射",
      });
      expect(modelMappingToggle).toBeChecked();
      expect(modelMappingToggle).toBeDisabled();
    },
  );

  it("编辑模型映射的菜单显示名时保持输入框焦点", () => {
    renderForm({
      name: "Proxy Provider",
      settingsConfig: {
        env: {
          ANTHROPIC_BASE_URL: "https://api.example.com",
          ANTHROPIC_AUTH_TOKEN: "sk-test",
        },
      },
      meta: {
        claudeDesktopMode: "proxy",
        claudeDesktopModelRoutes: {
          "claude-old": {
            model: "upstream-old",
          },
        },
      },
    });

    // 固定四档（Sonnet / Opus / Fable / Haiku）下有四个菜单显示名输入，取 Sonnet（首个）。
    const input = screen.getAllByPlaceholderText(
      "DeepSeek V4 Pro",
    )[0] as HTMLInputElement;
    input.focus();

    fireEvent.change(input, { target: { value: "DeepSeek V4 Pro" } });

    const currentInput = screen.getAllByPlaceholderText(
      "DeepSeek V4 Pro",
    )[0] as HTMLInputElement;
    expect(currentInput).toHaveValue("DeepSeek V4 Pro");
    expect(document.activeElement).toBe(currentInput);
  });

  it("编辑直连模型列表的模型 ID 时保持输入框焦点", () => {
    renderForm({
      name: "Direct Provider",
      settingsConfig: {
        env: {
          ANTHROPIC_BASE_URL: "https://api.example.com",
          ANTHROPIC_AUTH_TOKEN: "sk-test",
        },
      },
      meta: {
        claudeDesktopMode: "direct",
        claudeDesktopModelRoutes: {
          "claude-old": {
            model: "claude-old",
          },
        },
      },
    });

    const input = screen.getByPlaceholderText(
      "claude-sonnet-4-6",
    ) as HTMLInputElement;
    input.focus();

    fireEvent.change(input, { target: { value: "claude-12345" } });

    const currentInput = screen.getByPlaceholderText(
      "claude-sonnet-4-6",
    ) as HTMLInputElement;
    expect(currentInput).toHaveValue("claude-12345");
    expect(document.activeElement).toBe(currentInput);
  });

  it("代理模式始终渲染 Sonnet / Opus / Fable / Haiku 四档（即使只配了一档）", () => {
    renderForm({
      name: "Proxy Provider",
      settingsConfig: {
        env: {
          ANTHROPIC_BASE_URL: "https://api.example.com",
          ANTHROPIC_AUTH_TOKEN: "sk-test",
        },
      },
      meta: {
        claudeDesktopMode: "proxy",
        claudeDesktopModelRoutes: {
          "claude-sonnet-4-6": { model: "upstream-sonnet" },
        },
      },
    });

    // 固定四档：每档各一个「菜单显示名」输入框，无论初始只配了几档。
    // Haiku 档的占位示例是 "DeepSeek V4 Flash"、其余三档是 "DeepSeek V4 Pro"
    // （见组件的 role-consistent 占位逻辑），故用正则同时匹配两种占位、数满四档。
    expect(
      screen.getAllByPlaceholderText(/DeepSeek V4 (Pro|Flash)/),
    ).toHaveLength(4);
  });

  it("代理模式初始无路由且默认路由未就绪时不渲染空四档", () => {
    // mock 的 getClaudeDesktopDefaultRoutes 返回 []，模拟默认路由尚未就绪。
    // 修复前：normalizeProxyRows([]) 会渲染空行并把 routes.length 撑起来，
    // 永久挡住 seed effect 的默认路由回填。修复后应保持空、等待 seed。
    renderForm({
      name: "Proxy Provider",
      settingsConfig: {
        env: {
          ANTHROPIC_BASE_URL: "https://api.example.com",
          ANTHROPIC_AUTH_TOKEN: "sk-test",
        },
      },
      meta: {
        claudeDesktopMode: "proxy",
        claudeDesktopModelRoutes: {},
      },
    });

    expect(screen.queryAllByPlaceholderText("DeepSeek V4 Pro")).toHaveLength(0);
  });

  it("保存模型映射时补齐固定四档并把留空档回填为 Sonnet 模型", async () => {
    const onSubmit = vi.fn();
    renderForm(
      {
        name: "Proxy Provider",
        settingsConfig: {
          env: {
            ANTHROPIC_BASE_URL: "https://api.example.com",
            ANTHROPIC_AUTH_TOKEN: "sk-test",
          },
        },
        meta: {
          claudeDesktopMode: "proxy",
          claudeDesktopModelRoutes: {
            "claude-old": {
              model: "upstream-old",
            },
          },
        },
      },
      onSubmit,
    );

    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    const submitted = onSubmit.mock.calls[0][0];
    // claude-old 迁移到 Sonnet；留空的 Opus / Fable / Haiku 回填为 Sonnet 的
    // 上游模型，保证落库四档齐全，子 agent 调用的各档始终可解析。
    expect(submitted.meta.claudeDesktopModelRoutes).toMatchObject({
      "claude-sonnet-5": {
        model: "upstream-old",
        labelOverride: "upstream-old",
      },
      "claude-opus-4-8": { model: "upstream-old" },
      "claude-fable-5": { model: "upstream-old" },
      "claude-haiku-4-5": { model: "upstream-old" },
    });
    expect(Object.keys(submitted.meta.claudeDesktopModelRoutes).sort()).toEqual(
      [
        "claude-fable-5",
        "claude-haiku-4-5",
        "claude-opus-4-8",
        "claude-sonnet-5",
      ],
    );
  });

  it("回填空档时继承 Sonnet 的 1M 声明", async () => {
    const onSubmit = vi.fn();
    renderForm(
      {
        name: "Proxy Provider",
        settingsConfig: {
          env: {
            ANTHROPIC_BASE_URL: "https://api.example.com",
            ANTHROPIC_AUTH_TOKEN: "sk-test",
          },
        },
        meta: {
          claudeDesktopMode: "proxy",
          claudeDesktopModelRoutes: {
            "claude-sonnet-4-6": { model: "deepseek-v4-pro", supports1m: true },
          },
        },
      },
      onSubmit,
    );

    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    const routes = onSubmit.mock.calls[0][0].meta.claudeDesktopModelRoutes;
    // 留空的 Opus / Haiku 回填同一上游模型，1M 声明应与 Sonnet 一致。
    expect(routes["claude-sonnet-5"]).toMatchObject({
      model: "deepseek-v4-pro",
      supports1m: true,
    });
    expect(routes["claude-opus-4-8"]).toMatchObject({
      model: "deepseek-v4-pro",
      supports1m: true,
    });
    expect(routes["claude-haiku-4-5"]).toMatchObject({
      model: "deepseek-v4-pro",
      supports1m: true,
    });
  });

  it("保存直连模型列表时不会保留旧 route 作为隐藏映射目标", async () => {
    const onSubmit = vi.fn();
    renderForm(
      {
        name: "Direct Provider",
        settingsConfig: {
          env: {
            ANTHROPIC_BASE_URL: "https://api.example.com",
            ANTHROPIC_AUTH_TOKEN: "sk-test",
          },
        },
        meta: {
          claudeDesktopMode: "direct",
          claudeDesktopModelRoutes: {
            "claude-old": {
              model: "claude-old",
            },
          },
        },
      },
      onSubmit,
    );

    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    const submitted = onSubmit.mock.calls[0][0];
    expect(submitted.meta.claudeDesktopModelRoutes).toMatchObject({
      "claude-sonnet-5": {
        model: "claude-sonnet-5",
      },
    });
  });

  it("模型映射模式下显示完整 URL 开关，开启后标记未保存并写入 meta.isFullUrl", async () => {
    const onSubmit = vi.fn();
    const onDirtyChange = vi.fn();
    renderForm(
      {
        name: "Full URL Proxy",
        settingsConfig: {
          env: {
            ANTHROPIC_BASE_URL: "https://relay.example.com/custom/v1/messages",
            ANTHROPIC_AUTH_TOKEN: "sk-test",
          },
        },
        meta: {
          claudeDesktopMode: "proxy",
          claudeDesktopModelRoutes: {
            "claude-sonnet-5": { model: "deepseek-v4-pro" },
          },
        },
      },
      onSubmit,
      onDirtyChange,
    );

    const fullUrlSwitch = screen.getByRole("switch", {
      name: "完整 URL",
    });
    expect(fullUrlSwitch).not.toBeChecked();

    fireEvent.click(fullUrlSwitch);
    expect(fullUrlSwitch).toBeChecked();
    expect(onDirtyChange).toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    expect(onSubmit.mock.calls[0][0].meta.isFullUrl).toBe(true);
  });

  it("直连模式和托管 OAuth 隐藏完整 URL 开关，切回直连保存时清除 meta.isFullUrl", async () => {
    const onSubmit = vi.fn();
    renderForm(
      {
        name: "Proxy With FullUrl",
        settingsConfig: {
          env: {
            ANTHROPIC_BASE_URL: "https://relay.example.com/v1/messages",
            ANTHROPIC_AUTH_TOKEN: "sk-test",
          },
        },
        meta: {
          claudeDesktopMode: "proxy",
          isFullUrl: true,
          claudeDesktopModelRoutes: {
            "claude-sonnet-5": { model: "deepseek-v4-pro" },
          },
        },
      },
      onSubmit,
    );

    const fullUrlSwitch = screen.getByRole("switch", {
      name: "完整 URL",
    });
    expect(fullUrlSwitch).toBeChecked();

    // Switch to direct mode -> fullUrl switch disappears and meta.isFullUrl is cleared
    fireEvent.click(screen.getByRole("switch", { name: "需要模型映射" }));
    expect(
      screen.queryByRole("switch", { name: "完整 URL" }),
    ).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    expect(onSubmit.mock.calls[0][0].meta.isFullUrl).toBeUndefined();
    expect(onSubmit.mock.calls[0][0].meta.claudeDesktopModelRoutes).toEqual({});
    expect(onSubmit.mock.calls[0][0].meta.apiFormat).toBe("anthropic");
  });

  it("直连只沿用上游实际可识别的模型，切换模式保留各自草稿", async () => {
    const { onSubmit } = renderForm({
      name: "Separate drafts",
      settingsConfig: {
        env: {
          ANTHROPIC_BASE_URL: "https://example.com/v1",
          ANTHROPIC_AUTH_TOKEN: "test",
        },
      },
      meta: {
        claudeDesktopMode: "proxy",
        claudeDesktopModelRoutes: {
          "claude-sonnet-5": { model: "other", labelOverride: "Non-native" },
          "claude-opus-4-8": { model: "claude-opus-5-6", supports1m: true },
          "claude-haiku-4-5": { model: "claude-opus-5-6" },
        },
      },
    });
    const toggle = screen.getByRole("switch", { name: "需要模型映射" });
    fireEvent.click(toggle);
    const model = screen.getByLabelText("模型 1 ID");
    expect(model).toHaveValue("claude-opus-5-6");
    expect(screen.queryByLabelText("模型 2 ID")).toBeNull();
    fireEvent.change(model, { target: { value: "claude-opus-5-5" } });
    fireEvent.click(toggle);
    expect(screen.getByLabelText("Sonnet 菜单显示名")).toHaveValue(
      "Non-native",
    );
    expect(screen.getByLabelText("Opus 实际请求模型")).toHaveValue(
      "claude-opus-5-6",
    );
    fireEvent.click(toggle);
    expect(screen.getByLabelText("模型 1 ID")).toHaveValue("claude-opus-5-5");
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(onSubmit.mock.calls[0][0].meta.claudeDesktopModelRoutes).toEqual({
      "claude-opus-5-5": { model: "claude-opus-5-5", supports1m: true },
    });
  });

  it("选择 x-api-key 同时切换到 Messages 映射，取模型和发消息采用相同请求头", async () => {
    vi.mocked(fetchModelsForConfig).mockClear();
    const { onSubmit } = renderForm({
      name: "Native",
      settingsConfig: {
        env: {
          ANTHROPIC_BASE_URL: "https://example.com/tenant/v1",
          ANTHROPIC_AUTH_TOKEN: "test-only",
        },
      },
      meta: {
        claudeDesktopMode: "direct",
        apiFormat: "anthropic",
        claudeDesktopModelRoutes: {
          "claude-sonnet-5-6": { model: "claude-sonnet-5-6" },
        },
      },
    });
    const mapping = screen.getByRole("switch", { name: "需要模型映射" });
    expect(mapping).not.toBeChecked();
    fireEvent.click(screen.getByRole("radio", { name: "x-api-key" }));
    expect(mapping).toBeChecked();
    expect(mapping).toBeDisabled();
    expect(
      screen.getByRole("radio", { name: "Anthropic Messages" }),
    ).toBeChecked();
    fireEvent.click(screen.getByRole("button", { name: "获取模型" }));
    await waitFor(() =>
      expect(fetchModelsForConfig).toHaveBeenCalledWith(
        "https://example.com/tenant/v1",
        "test-only",
        false,
        undefined,
        undefined,
        undefined,
        true,
      ),
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const saved = onSubmit.mock.calls[0][0];
    expect(saved.meta.claudeDesktopMode).toBe("proxy");
    expect(saved.meta.claudeDesktopModelRoutes["claude-sonnet-5"].model).toBe(
      "claude-sonnet-5-6",
    );
    expect(JSON.parse(saved.settingsConfig).env).toEqual({
      ANTHROPIC_BASE_URL: "https://example.com/tenant/v1",
      ANTHROPIC_API_KEY: "test-only",
    });
    fireEvent.click(
      screen.getByRole("radio", { name: "Authorization: Bearer" }),
    );
    expect(mapping).toBeEnabled();
  });

  it.each([
    ["anthropic", "messages", true],
    ["openai_chat", "chat/completions", false],
    ["openai_responses", "responses", false],
  ] as const)(
    "映射 %s 的完整地址只查询同一目录下的模型",
    async (apiFormat, suffix, keyHeader) => {
      vi.mocked(fetchModelsForConfig).mockClear();
      const address = `https://example.org/v1/tenant%20a/v1/${suffix}/?deployment=test%2Fa`;
      renderForm({
        name: "Pasted endpoint",
        settingsConfig: {
          env: { ANTHROPIC_BASE_URL: address, ANTHROPIC_API_KEY: "test" },
        },
        meta: {
          apiFormat,
          claudeDesktopMode: "proxy",
          claudeDesktopModelRoutes: {
            "claude-sonnet-5": { model: "claude-sonnet-5-6" },
          },
        },
      });
      fireEvent.click(screen.getByRole("button", { name: "获取模型" }));
      await waitFor(() =>
        expect(fetchModelsForConfig).toHaveBeenCalledWith(
          address,
          "test",
          false,
          "https://example.org/v1/tenant%20a/v1/models?deployment=test%2Fa",
          undefined,
          undefined,
          keyHeader,
        ),
      );
    },
  );

  it("提示完整地址的协议冲突，改选后直接使用该地址的模型目录", async () => {
    vi.mocked(fetchModelsForConfig).mockClear();
    const address = "https://example.org/tenant/v1/responses";
    const { onSubmit } = renderForm({
      name: "Responses endpoint",
      settingsConfig: {
        env: { ANTHROPIC_BASE_URL: address, ANTHROPIC_AUTH_TOKEN: "test" },
      },
      meta: {
        claudeDesktopMode: "direct",
        apiFormat: "anthropic",
        claudeDesktopModelRoutes: {
          "claude-sonnet-5-6": { model: "claude-sonnet-5-6" },
        },
      },
    });
    const input = screen.getByDisplayValue(address);
    expect(input).toBeInvalid();
    expect(input).toHaveAccessibleDescription(
      /直连只支持 Anthropic Messages。.*选择 Responses/,
    );
    expect(screen.getByText("请检查地址")).toBeVisible();
    expect(screen.getByText("请检查协议")).toBeVisible();
    expect(screen.queryByText("已完成")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "获取模型" }));
    expect(fetchModelsForConfig).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("switch", { name: "需要模型映射" }));
    expect(screen.getByText(/地址对应 Responses/)).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "获取模型" }));
    expect(fetchModelsForConfig).not.toHaveBeenCalled();
    const explicit = screen.getByRole("switch", { name: "完整 URL" });
    fireEvent.click(explicit);
    expect(screen.queryByText(/地址对应 Responses/)).toBeNull();
    fireEvent.click(explicit);
    fireEvent.click(screen.getByRole("radio", { name: "Responses" }));
    expect(screen.queryByText(/地址对应 Responses/)).toBeNull();
    expect(input).toBeValid();
    expect(screen.queryByText("请检查地址")).toBeNull();
    expect(screen.queryByText("请检查协议")).toBeNull();
    expect(screen.getAllByText("已完成")).toHaveLength(2);
    fireEvent.click(screen.getByRole("button", { name: "获取模型" }));
    await waitFor(() =>
      expect(fetchModelsForConfig).toHaveBeenCalledWith(
        address,
        "test",
        false,
        "https://example.org/tenant/v1/models",
        undefined,
        undefined,
        false,
      ),
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(onSubmit.mock.calls[0][0].meta.apiFormat).toBe("openai_responses");
  });

  it("切换协议后不被隐藏的 x-api-key 选项锁在映射模式", async () => {
    const { onSubmit } = renderForm({
      name: "Protocol switch",
      settingsConfig: {
        env: {
          ANTHROPIC_BASE_URL: "https://example.org/v1",
          ANTHROPIC_API_KEY: "test",
        },
      },
      meta: {
        apiFormat: "anthropic",
        claudeDesktopMode: "proxy",
        claudeDesktopModelRoutes: {
          "claude-sonnet-5": { model: "claude-sonnet-5-6" },
        },
      },
    });
    const mapping = screen.getByRole("switch", { name: "需要模型映射" });
    expect(mapping).toBeDisabled();
    fireEvent.click(screen.getByRole("radio", { name: "Responses" }));
    expect(mapping).toBeEnabled();
    fireEvent.click(screen.getByRole("radio", { name: "Anthropic Messages" }));
    expect(screen.getByRole("radio", { name: "x-api-key" })).toBeChecked();
    expect(mapping).toBeDisabled();
    fireEvent.click(screen.getByRole("radio", { name: "Chat Completions" }));
    fireEvent.click(mapping);
    expect(
      screen.getByRole("radio", { name: "Authorization: Bearer" }),
    ).toBeChecked();
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const saved = onSubmit.mock.calls[0][0];
    expect(saved.meta.claudeDesktopMode).toBe("direct");
    expect(saved.meta.apiFormat).toBe("anthropic");
    expect(JSON.parse(saved.settingsConfig).env).toEqual({
      ANTHROPIC_BASE_URL: "https://example.org/v1",
      ANTHROPIC_AUTH_TOKEN: "test",
    });
  });

  it("只支持 x-api-key 的配置不把密钥改为 Bearer 直连", async () => {
    const { onSubmit } = renderForm({
      name: "Key based",
      settingsConfig: {
        env: {
          ANTHROPIC_BASE_URL: "https://example.com",
          ANTHROPIC_API_KEY: "test-only",
        },
      },
      meta: {
        claudeDesktopMode: "direct",
        apiFormat: "anthropic",
        claudeDesktopModelRoutes: {
          "claude-sonnet-5": { model: "claude-sonnet-5" },
        },
      },
    });
    const toggle = screen.getByRole("switch", { name: "需要模型映射" });
    expect(toggle).toBeChecked();
    expect(toggle).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const saved = onSubmit.mock.calls[0][0];
    expect(saved.meta.claudeDesktopMode).toBe("proxy");
    expect(JSON.parse(saved.settingsConfig).env).toEqual({
      ANTHROPIC_BASE_URL: "https://example.com",
      ANTHROPIC_API_KEY: "test-only",
    });
  });

  it("无效直连地址在获取模型和保存之前标错，改正后恢复", async () => {
    vi.mocked(fetchModelsForConfig).mockClear();
    const address = "https://example.org/tenant/v1/messages?deployment=test";
    const { onSubmit } = renderForm({
      name: "Direct",
      settingsConfig: {
        env: { ANTHROPIC_BASE_URL: address, ANTHROPIC_AUTH_TOKEN: "test" },
      },
      meta: { claudeDesktopMode: "direct" },
    });
    const input = screen.getByDisplayValue(address);
    expect(input).toBeInvalid();
    expect(input).toHaveAccessibleDescription(
      /不要包含账号密码、查询参数或片段/,
    );
    expect(screen.getByText("请检查地址")).toBeVisible();
    expect(screen.queryByText("请检查协议")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "获取模型" }));
    expect(fetchModelsForConfig).not.toHaveBeenCalled();
    fireEvent.change(input, {
      target: { value: "https://example.org/tenant/v1" },
    });
    expect(input).toBeValid();
    expect(screen.queryByText("请检查地址")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
  });

  it("直连获取模型使用 Desktop 实际目录地址，保存时不改用户输入的上游路径", async () => {
    vi.mocked(fetchModelsForConfig).mockClear();
    const address = "http://[::1]:8080/prefix/v1/messages";
    const { onSubmit } = renderForm({
      name: "Native gateway",
      settingsConfig: {
        env: { ANTHROPIC_BASE_URL: address, ANTHROPIC_AUTH_TOKEN: "test" },
      },
      meta: {
        claudeDesktopMode: "direct",
        claudeDesktopModelRoutes: {
          "claude-sonnet-5": { model: "claude-sonnet-5" },
        },
      },
    });
    fireEvent.click(screen.getByRole("button", { name: "获取模型" }));
    await waitFor(() =>
      expect(fetchModelsForConfig).toHaveBeenCalledWith(
        address,
        "test",
        false,
        "http://[::1]:8080/prefix/v1/models",
        undefined,
        undefined,
        false,
      ),
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(
      JSON.parse(onSubmit.mock.calls[0][0].settingsConfig).env
        .ANTHROPIC_BASE_URL,
    ).toBe(address);
  });

  it("托管 OAuth 模式下不显示完整 URL 开关", () => {
    renderForm({
      name: "Copilot OAuth",
      category: "third_party",
      settingsConfig: { env: {} },
      meta: {
        providerType: "github_copilot",
        claudeDesktopMode: "proxy",
        claudeDesktopModelRoutes: {
          "claude-sonnet-5": { model: "claude-sonnet-4.5" },
        },
      },
    });

    expect(
      screen.queryByRole("switch", { name: "完整 URL" }),
    ).not.toBeInTheDocument();
  });

  it("菜单显示名输入框在中文 IME 组合期间不会提前提交拼音", () => {
    const onDirtyChange = vi.fn();
    renderForm(
      {
        name: "IME Proxy Provider",
        settingsConfig: {
          env: {
            ANTHROPIC_BASE_URL: "https://api.example.com",
            ANTHROPIC_AUTH_TOKEN: "sk-test",
          },
        },
        meta: {
          claudeDesktopMode: "proxy",
          claudeDesktopModelRoutes: {
            "claude-sonnet-5": { model: "deepseek-v4-pro" },
          },
        },
      },
      vi.fn(),
      onDirtyChange,
    );

    const input = screen.getByLabelText(
      "Sonnet 菜单显示名",
    ) as HTMLInputElement;
    onDirtyChange.mockClear();

    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "zhongwen" } });
    expect(input).toHaveValue("zhongwen");
    expect(onDirtyChange).not.toHaveBeenCalled();

    fireEvent.compositionEnd(input, { target: { value: "中文模型" } });
    expect(input).toHaveValue("中文模型");
    expect(onDirtyChange).toHaveBeenCalled();
  });
});
