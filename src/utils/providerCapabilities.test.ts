import { describe, it, expect } from "vitest";
import type { Provider } from "@/types";
import type { AppId } from "@/lib/api";
import { providerNeedsRouting } from "@/utils/providerCapabilities";

function mkProvider(overrides: Partial<Provider> = {}): Provider {
  return { id: "p1", name: "Test", settingsConfig: {}, ...overrides };
}

// wire_api 取自 config.toml；chat_completions 需转换（需路由），responses 直连。
const codexConfig = (wireApi: "chat_completions" | "responses") =>
  `model_provider = "custom"\n\n[model_providers.custom]\nname = "X"\nbase_url = "https://x.example/v1"\nwire_api = "${wireApi}"\n`;

describe("providerNeedsRouting", () => {
  it("官方供应商一律不需要路由（即便 providerType 是 OAuth）", () => {
    const apps: AppId[] = ["claude", "codex", "claude-desktop"];
    for (const app of apps) {
      expect(
        providerNeedsRouting(
          app,
          mkProvider({
            id: app + "-official",
            category: "official",
            meta: { providerType: "xai_oauth" },
          }),
        ),
      ).toBe(false);
    }
  });

  it("Claude Desktop uses the fixed login ID even for old or imported categories", () => {
    const imported = mkProvider({
      category: "official",
      meta: { claudeDesktopMode: "proxy" },
    });
    expect(providerNeedsRouting("claude-desktop", imported)).toBe(true);
    expect(
      providerNeedsRouting("claude-desktop", {
        ...imported,
        category: "third_party",
        id: "claude-desktop-official",
      }),
    ).toBe(false);
  });

  describe("托管 OAuth：providerType 权威，与 apiFormat 无关（P2）", () => {
    it("Claude 下 xai_oauth 需要路由", () => {
      expect(
        providerNeedsRouting(
          "claude",
          mkProvider({
            meta: { providerType: "xai_oauth", apiFormat: "openai_responses" },
          }),
        ),
      ).toBe(true);
    });

    it("Claude 下 codex_oauth 即便 apiFormat 被改成 anthropic 仍需路由", () => {
      expect(
        providerNeedsRouting(
          "claude",
          mkProvider({
            meta: { providerType: "codex_oauth", apiFormat: "anthropic" },
          }),
        ),
      ).toBe(true);
    });

    it("Claude 下 codex_oauth 即便 apiFormat 缺省（旧数据）仍需路由", () => {
      expect(
        providerNeedsRouting(
          "claude",
          mkProvider({ meta: { providerType: "codex_oauth" } }),
        ),
      ).toBe(true);
    });

    it("Claude 下 github_copilot 需要路由", () => {
      expect(
        providerNeedsRouting(
          "claude",
          mkProvider({
            meta: { providerType: "github_copilot", apiFormat: "openai_chat" },
          }),
        ),
      ).toBe(true);
    });

    it("Codex 下 xai_oauth 需要路由（原生 Responses 也要注入 token）", () => {
      expect(
        providerNeedsRouting(
          "codex",
          mkProvider({
            meta: { providerType: "xai_oauth", apiFormat: "openai_responses" },
          }),
        ),
      ).toBe(true);
    });

    it("grokbuild 下 xai_oauth 需要路由", () => {
      expect(
        providerNeedsRouting(
          "grokbuild",
          mkProvider({
            meta: { providerType: "xai_oauth", apiFormat: "openai_responses" },
          }),
        ),
      ).toBe(true);
    });
  });

  describe("Claude 非 OAuth 按格式判定", () => {
    it("anthropic 原生直连不需要路由", () => {
      expect(
        providerNeedsRouting(
          "claude",
          mkProvider({ meta: { apiFormat: "anthropic" } }),
        ),
      ).toBe(false);
    });

    it("apiFormat 缺省视为原生直连，不需要路由", () => {
      expect(providerNeedsRouting("claude", mkProvider({ meta: {} }))).toBe(
        false,
      );
    });

    it("openai_chat 需要路由", () => {
      expect(
        providerNeedsRouting(
          "claude",
          mkProvider({ meta: { apiFormat: "openai_chat" } }),
        ),
      ).toBe(true);
    });

    it("openai_responses 需要路由", () => {
      expect(
        providerNeedsRouting(
          "claude",
          mkProvider({ meta: { apiFormat: "openai_responses" } }),
        ),
      ).toBe(true);
    });
  });

  describe("Codex 非 OAuth 按格式判定（Responses 直连）", () => {
    it("原生 Responses 不需要路由", () => {
      expect(
        providerNeedsRouting(
          "codex",
          mkProvider({ meta: { apiFormat: "openai_responses" } }),
        ),
      ).toBe(false);
    });

    it("Chat 格式需要路由", () => {
      expect(
        providerNeedsRouting(
          "codex",
          mkProvider({ meta: { apiFormat: "openai_chat" } }),
        ),
      ).toBe(true);
    });

    it("Anthropic 格式需要路由", () => {
      expect(
        providerNeedsRouting(
          "codex",
          mkProvider({ meta: { apiFormat: "anthropic" } }),
        ),
      ).toBe(true);
    });

    it("config 里 wire_api=chat_completions 需要路由", () => {
      expect(
        providerNeedsRouting(
          "codex",
          mkProvider({
            settingsConfig: { config: codexConfig("chat_completions") },
          }),
        ),
      ).toBe(true);
    });

    it("config 里 wire_api=responses 不需要路由", () => {
      expect(
        providerNeedsRouting(
          "codex",
          mkProvider({ settingsConfig: { config: codexConfig("responses") } }),
        ),
      ).toBe(false);
    });

    it("apiFormat 与 wire_api 都缺省时保守开启路由", () => {
      expect(providerNeedsRouting("codex", mkProvider({ meta: {} }))).toBe(
        true,
      );
    });

    it("原生 Responses 配置自定义 User-Agent 时仍需路由", () => {
      expect(
        providerNeedsRouting(
          "codex",
          mkProvider({
            meta: {
              apiFormat: "openai_responses",
              customUserAgent: "Chimera-Test/1.0",
            },
          }),
        ),
      ).toBe(true);
    });

    it("原生 Responses 配置请求覆盖时仍需路由", () => {
      expect(
        providerNeedsRouting(
          "codex",
          mkProvider({
            meta: {
              apiFormat: "openai_responses",
              localProxyRequestOverrides: {
                headers: { "x-test": "enabled" },
              },
            },
          }),
        ),
      ).toBe(true);
    });
  });

  describe("Claude Desktop 路由判定", () => {
    it("proxy 模式需要路由", () => {
      expect(
        providerNeedsRouting(
          "claude-desktop",
          mkProvider({ meta: { claudeDesktopMode: "proxy" } }),
        ),
      ).toBe(true);
    });

    it.each(["github_copilot", "codex_oauth", "xai_oauth"])(
      "direct 模式的托管 OAuth %s 仍需要路由",
      (providerType) => {
        expect(
          providerNeedsRouting(
            "claude-desktop",
            mkProvider({
              meta: {
                providerType,
                claudeDesktopMode: "direct",
              },
            }),
          ),
        ).toBe(true);
      },
    );
  });
});
