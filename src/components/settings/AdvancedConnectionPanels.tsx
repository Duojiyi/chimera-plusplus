import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { settingsApi } from "@/lib/api/settings";
import { GlobalProxySettings } from "@/components/settings/GlobalProxySettings";
import { useGlobalProxyUrl } from "@/hooks/useGlobalProxy";
import { AutoFailoverConfigPanel } from "@/components/proxy/AutoFailoverConfigPanel";
import { FailoverQueueManager } from "@/components/proxy/FailoverQueueManager";
import { invoke } from "@tauri-apps/api/core";
import type { ProxyStatus, ProxyTakeoverStatus } from "@/types/proxy";

export function OutboundProxyPanel() {
  const query = useGlobalProxyUrl();
  if (query.isLoading) return <p role="status">正在读取全局代理…</p>;
  if (query.isError)
    return (
      <div role="alert">
        读取全局代理失败。
        <button onClick={() => void query.refetch()}>重试</button>
      </div>
    );
  return (
    <>
      <GlobalProxySettings />
      <CodexUpdateProxyPreference />
    </>
  );
}

function CodexUpdateProxyPreference() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const key = ["codexUpdateNetworkPreference"] as const;
  const preference = useQuery({
    queryKey: key,
    queryFn: async () =>
      (await settingsApi.get()).codexAllowDirectFallback ?? false,
    retry: false,
  });
  const save = useMutation({
    mutationFn: (enabled: boolean) =>
      settingsApi.patchPreferences({ codexAllowDirectFallback: enabled }),
    onSuccess: (updated) => {
      client.setQueryData(key, updated.codexAllowDirectFallback ?? false);
    },
  });
  if (preference.isLoading) return null;
  if (preference.isError)
    return (
      <div role="alert" className="text-sm">
        {t("settings.codexUpdateProxyLoadError")}{" "}
        <button type="button" onClick={() => void preference.refetch()}>
          {t("common.refresh")}
        </button>
      </div>
    );
  return (
    <div className="space-y-2 rounded-lg border p-3 text-sm">
      <label className="flex items-start gap-2">
        <input
          type="checkbox"
          className="mt-1"
          checked={preference.data ?? false}
          disabled={save.isPending || preference.isFetching}
          aria-describedby="codex-update-direct-fallback-hint"
          onChange={(event) => save.mutate(event.currentTarget.checked)}
        />
        {t("settings.codexUpdateDirectFallback")}
      </label>
      <p
        id="codex-update-direct-fallback-hint"
        className="text-muted-foreground"
      >
        {t("settings.codexUpdateDirectFallbackHint")}
      </p>
      {save.isError && (
        <p role="alert">{t("settings.codexUpdateProxySaveError")}</p>
      )}
    </div>
  );
}

export function FailoverSettingsPanel() {
  const [app, setApp] = useState<"claude" | "codex" | "gemini">("codex");
  const status = useQuery({
    queryKey: ["proxyStatus"],
    queryFn: () => invoke<ProxyStatus>("get_proxy_status"),
    retry: false,
  });
  const takeover = useQuery({
    queryKey: ["proxyTakeoverStatus"],
    queryFn: () => invoke<ProxyTakeoverStatus>("get_proxy_takeover_status"),
    retry: false,
  });
  const reading = status.isFetching || takeover.isFetching;
  const failed = status.isError || takeover.isError;
  const tool = { codex: "Codex", claude: "Claude Code", gemini: "Gemini" }[app];
  const readOnlyReason = !status.data?.running
    ? "本地代理未运行"
    : !takeover.data?.[app]
      ? `${tool} 未使用本地代理`
      : null;
  const disabled = reading || failed || Boolean(readOnlyReason);
  return (
    <section aria-label="自动故障转移管理" className="space-y-3">
      <p>自动切换线路可能产生额外费用。</p>
      <label>
        故障转移工具{" "}
        <select
          aria-label="故障转移工具"
          value={app}
          onChange={(event) => setApp(event.target.value as typeof app)}
        >
          <option value="codex">Codex</option>
          <option value="claude">Claude Code</option>
          <option value="gemini">Gemini</option>
        </select>
      </label>
      <button
        type="button"
        disabled={reading}
        onClick={() => {
          void status.refetch();
          void takeover.refetch();
        }}
      >
        刷新代理状态
      </button>
      {reading ? (
        <p role="status">正在读取代理状态…</p>
      ) : failed ? (
        <p role="alert">
          无法读取代理状态。当前只读，请点击「刷新代理状态」重试。
        </p>
      ) : readOnlyReason ? (
        <p role="status">
          {readOnlyReason}。
          {app === "codex"
            ? "当前只读，直连线路无需开启。需要自动切换时，请在「线路」选择使用本地路由的第三方线路，再刷新代理状态。"
            : `${tool} 的故障转移设置目前只读，仅使用本地代理时可编辑。`}
        </p>
      ) : null}
      <FailoverQueueManager
        key={`queue-${app}`}
        appType={app}
        disabled={disabled}
      />
      <details className="chimera-disclosure is-inline">
        <summary>重试、超时与熔断参数</summary>
        <div className="chimera-disclosure-body">
          <AutoFailoverConfigPanel
            key={`config-${app}`}
            appType={app}
            disabled={disabled}
          />
        </div>
      </details>
    </section>
  );
}
