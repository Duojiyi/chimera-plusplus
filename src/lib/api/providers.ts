import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  Provider,
  UniversalProvider,
  UniversalProvidersMap,
} from "@/types";
import type { AppId } from "./types";

export interface ProviderSortUpdate {
  id: string;
  sortIndex: number;
}

export interface ProviderSwitchEvent {
  appType: AppId;
  providerId: string;
}

export interface SwitchResult {
  warnings: string[];
  routingChanged: boolean;
  routingEnabled?: boolean | null;
}

export interface DesktopProviderSwitchOutcome {
  status: "desktop_running" | "done";
  wasRunning: boolean;
  restarted: boolean;
  warnings: string[];
}

export interface OpenTerminalOptions {
  cwd?: string;
}

/** The Codex line live config runs, decided in the backend on raw values. */
export interface CurrentProviderResolution {
  id: string | null;
  source: "live" | "stored" | "external" | "none";
}

export interface ProviderUpdateOptions {
  /** Selection shown by the editor; checked by the backend in the write lock. */
  expectedInUse?: boolean;
  /** Remove the stored API key. An empty or masked key field alone means
   * "unchanged", because rows reach the renderer with secrets withheld. */
  clearApiKey?: boolean;
  /** Codex only: stage this text before activating the line, in one transaction. */
  commonConfigSnippet?: string;
}

export interface ClaudeDesktopStatus {
  /** Best-effort executable discovery; no match does not prove not installed. */
  installationPath?: string | null;
  supported: boolean;
  configured: boolean;
  appliedId?: string | null;
  profilePath?: string | null;
  configLibraryPath?: string | null;
  mode?: "direct" | "proxy" | null;
  proxyRunning: boolean;
  staleRawModels: boolean;
  missingRouteMappings: boolean;
  gatewayTokenConfigured: boolean;
  /** Local deployment files, not the signed-in account or the saved selection. */
  deploymentMode?: "official" | "thirdParty" | "unknown";
  profileIssue?:
    | "unreadable"
    | "deployment"
    | "inactive"
    | "missing"
    | "endpoint"
    | "auth"
    | "models"
    | "invalid"
    | null;
}

export interface ClaudeDesktopDefaultRoute {
  routeId: string;
  envKey: string;
  supports1m: boolean;
}

export const providersApi = {
  async switchClaudeDesktop(
    id: string,
    closeDesktop = false,
    provider?: Provider,
  ): Promise<DesktopProviderSwitchOutcome> {
    return await invoke("switch_claude_desktop_provider", {
      id,
      closeDesktop,
      provider,
    });
  },

  async getAll(appId: AppId): Promise<Record<string, Provider>> {
    return await invoke("get_providers", { app: appId });
  },

  async getCurrent(appId: AppId): Promise<string> {
    return await invoke("get_current_provider", { app: appId });
  },

  async getCodexCurrentResolution(): Promise<CurrentProviderResolution> {
    return await invoke("get_codex_current_provider_resolution");
  },

  async add(
    provider: Provider,
    appId: AppId,
    addToLive?: boolean,
  ): Promise<boolean> {
    return await invoke("add_provider", { provider, app: appId, addToLive });
  },

  async addAndActivate(
    provider: Provider,
    appId: AppId,
    addToLive?: boolean,
    commonConfigSnippet?: string,
  ): Promise<boolean> {
    return await invoke("add_and_activate_provider", {
      provider,
      app: appId,
      addToLive,
      commonConfigSnippet,
    });
  },

  async update(
    provider: Provider,
    appId: AppId,
    originalId?: string,
    options?: ProviderUpdateOptions,
  ): Promise<boolean> {
    return await invoke("update_provider", {
      provider,
      app: appId,
      originalId,
      clearApiKey: options?.clearApiKey,
      expectedInUse: options?.expectedInUse,
    });
  },

  async updateAndActivate(
    provider: Provider,
    appId: AppId,
    originalId?: string,
    options?: ProviderUpdateOptions,
  ): Promise<boolean> {
    return await invoke("update_and_activate_provider", {
      provider,
      app: appId,
      originalId,
      clearApiKey: options?.clearApiKey,
      expectedInUse: options?.expectedInUse,
      commonConfigSnippet: options?.commonConfigSnippet,
    });
  },

  async delete(id: string, appId: AppId): Promise<boolean> {
    return await invoke("delete_provider", { id, app: appId });
  },

  /**
   * Remove provider from live config only (for additive mode apps like OpenCode)
   * Does NOT delete from database - provider remains in the list
   */
  async removeFromLiveConfig(id: string, appId: AppId): Promise<boolean> {
    return await invoke("remove_provider_from_live_config", { id, app: appId });
  },

  async switch(id: string, appId: AppId): Promise<SwitchResult> {
    return await invoke("switch_provider", { id, app: appId });
  },

  async importDefault(appId: AppId): Promise<boolean> {
    return await invoke("import_default_config", { app: appId });
  },

  async importClaudeDesktopFromClaude(): Promise<number> {
    return await invoke("import_claude_desktop_providers_from_claude");
  },

  async ensureClaudeDesktopOfficialProvider(): Promise<boolean> {
    return await invoke("ensure_claude_desktop_official_provider");
  },

  async ensureGrokBuildOfficialProvider(): Promise<boolean> {
    return await invoke("ensure_grokbuild_official_provider");
  },

  async getClaudeDesktopStatus(): Promise<ClaudeDesktopStatus> {
    return await invoke("get_claude_desktop_status");
  },

  async getClaudeDesktopDefaultRoutes(): Promise<ClaudeDesktopDefaultRoute[]> {
    return await invoke("get_claude_desktop_default_routes");
  },

  async updateTrayMenu(): Promise<boolean> {
    return await invoke("update_tray_menu");
  },

  async updateSortOrder(
    updates: ProviderSortUpdate[],
    appId: AppId,
  ): Promise<boolean> {
    return await invoke("update_providers_sort_order", { updates, app: appId });
  },

  async onSwitched(
    handler: (event: ProviderSwitchEvent) => void,
  ): Promise<UnlistenFn> {
    return await listen("provider-switched", (event) => {
      const payload = event.payload as ProviderSwitchEvent;
      handler(payload);
    });
  },

  /**
   * 打开指定提供商的终端
   * 任何提供商都可以打开终端，不受是否为当前激活提供商的限制
   * 终端会使用该提供商特定的 API 配置，不影响全局设置
   */
  async openTerminal(
    providerId: string,
    appId: AppId,
    options?: OpenTerminalOptions,
  ): Promise<boolean> {
    const { cwd } = options ?? {};
    return await invoke("open_provider_terminal", {
      providerId,
      app: appId,
      cwd,
    });
  },

  /**
   * 从 OpenCode live 配置导入供应商到数据库
   * OpenCode 特有功能：由于累加模式，用户可能已在 opencode.json 中配置供应商
   */
  async importOpenCodeFromLive(): Promise<number> {
    return await invoke("import_opencode_providers_from_live");
  },

  /**
   * 获取 OpenCode live 配置中的供应商 ID 列表
   * 用于前端判断供应商是否已添加到 opencode.json
   */
  async getOpenCodeLiveProviderIds(): Promise<string[]> {
    return await invoke("get_opencode_live_provider_ids");
  },
};

// ============================================================================
// 统一供应商（Universal Provider）API
// ============================================================================

export const universalProvidersApi = {
  /**
   * 获取所有统一供应商
   */
  async getAll(): Promise<UniversalProvidersMap> {
    return await invoke("get_universal_providers");
  },

  /**
   * 获取单个统一供应商
   */
  async get(id: string): Promise<UniversalProvider | null> {
    return await invoke("get_universal_provider", { id });
  },

  /**
   * 添加或更新统一供应商
   */
  async upsert(provider: UniversalProvider): Promise<boolean> {
    return await invoke("upsert_universal_provider", { provider });
  },

  /**
   * 删除统一供应商
   */
  async delete(id: string): Promise<boolean> {
    return await invoke("delete_universal_provider", { id });
  },

  /**
   * 手动同步统一供应商到各应用
   */
  async sync(id: string): Promise<boolean> {
    return await invoke("sync_universal_provider", { id });
  },
};
