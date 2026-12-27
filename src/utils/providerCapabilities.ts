import type { AppId } from "@/lib/api";
import type { Provider } from "@/types";
import { isOAuthProviderType } from "@/config/constants";
import {
  extractCodexWireApi,
  isCodexAnthropicWireApi,
  isCodexChatWireApi,
} from "@/utils/providerConfigUtils";

export const CODEX_OFFICIAL_PROVIDER_ID = "codex-official";
export const GROKBUILD_OFFICIAL_PROVIDER_ID = "grokbuild-official";
export const CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID = "claude-desktop-official";

/** The reserved ID is the only Desktop line which restores first-party login. */
export function isOfficialLine(
  appId: AppId,
  provider: Pick<Provider, "id" | "category">,
): boolean {
  return appId === "claude-desktop"
    ? provider.id === CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID
    : provider.category === "official";
}

/** Keep the UI capability rule aligned with the Rust takeover policy. */
export function supportsOfficialProxyTakeover(
  appId: AppId,
  provider: Pick<Provider, "id" | "category">,
): boolean {
  return (
    appId === "codex" &&
    provider.id === CODEX_OFFICIAL_PROVIDER_ID &&
    provider.category === "official"
  );
}

/**
 * 供应商在指定应用下是否必须开启路由接管才能正常工作（badge 与切换警告共用的权威谓词）。
 *
 * 权威信号是 `providerType`：托管 OAuth 供应商的凭据由本地代理按请求注入
 * （见 `forwarder.rs`，注入发生在转发路径上，请求必须经过代理 = 接管当前应用），
 * 且后端按 providerType 强制托管认证/格式而**无视 apiFormat**。因此 apiFormat
 * 只是可能被用户改动或旧数据缺省的次要信号，OAuth 供应商一律以 providerType 判定。
 *
 * - Claude Desktop 的普通供应商按 direct/proxy 模式判定；托管 OAuth 没有
 *   direct 逃生口（后端同样拒绝），始终需要本地路由。
 * - claude / codex / grokbuild 的托管 OAuth 同样恒需路由；非 OAuth 则按
 *   各自原生格式及完整 URL 模式判断是否需要本地处理。
 */
export function providerNeedsRouting(
  appId: AppId,
  provider: Provider,
): boolean {
  if (isOfficialLine(appId, provider)) return false;

  const isManagedOAuth = isOAuthProviderType(provider.meta?.providerType);

  // Desktop 普通供应商由表单模式决定；托管 OAuth 的 token 只能由代理注入。
  if (appId === "claude-desktop") {
    return isManagedOAuth || provider.meta?.claudeDesktopMode === "proxy";
  }

  if (appId !== "claude" && appId !== "codex" && appId !== "grokbuild") {
    return false;
  }

  // 托管 OAuth：凭据由代理注入，与 apiFormat 无关，必须接管。
  if (isManagedOAuth) return true;

  if (appId === "claude") {
    const fmt = provider.meta?.apiFormat;
    // Claude 原生是 Anthropic 格式，任何非 anthropic 格式都需要代理转换。
    return provider.meta?.isFullUrl === true || (!!fmt && fmt !== "anthropic");
  }

  if (appId === "codex" || appId === "grokbuild") {
    const fmt = provider.meta?.apiFormat;
    const overrides = provider.meta?.localProxyRequestOverrides;
    const usesLocalProxyFeatures =
      !!provider.meta?.customUserAgent?.trim() ||
      (!!overrides &&
        (Object.keys(overrides.headers ?? {}).length > 0 ||
          overrides.body !== undefined));

    // 完整 URL、协议转换以及仅在本地代理生效的请求改写都必须接管。
    if (
      provider.meta?.isFullUrl === true ||
      fmt === "openai_chat" ||
      fmt === "anthropic" ||
      usesLocalProxyFeatures
    )
      return true;

    const config = (provider.settingsConfig as Record<string, unknown>)?.config;
    const wireApi =
      typeof config === "string" ? extractCodexWireApi(config) : undefined;
    if (isCodexChatWireApi(wireApi) || isCodexAnthropicWireApi(wireApi)) {
      return true;
    }
    if (wireApi?.trim().toLowerCase() === "responses") return false;

    // apiFormat 缺省时由后端按请求模型族选择协议；保守接管可确保
    // Claude/Chat 模型仍能转换为本地 Codex Responses 请求。
    return fmt == null;
  }

  return false;
}
