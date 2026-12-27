import { lazy, Suspense, useEffect, useState } from "react";
import { toolRegistryApi, type ToolInfo } from "@/lib/api/toolRegistry";
import registry from "@/shared/tool-registry.json";
import type { Settings } from "@/types";
import { toolDisplayNames } from "./toolBadges";

const AboutSection = lazy(() =>
  import("./AboutSection").then((module) => ({ default: module.AboutSection })),
);

const registeredIds = new Set(registry.map(({ id }) => id));

function isRegistry(rows: ToolInfo[]): boolean {
  if (!Array.isArray(rows)) return false;
  const seen = new Set<string>();
  for (const row of rows) {
    if (
      !row ||
      typeof row !== "object" ||
      !registeredIds.has(row.id) ||
      seen.has(row.id) ||
      (row.mode !== "switch" && row.mode !== "additive") ||
      !["importConfirm", "importOnly", "reject"].includes(row.deeplink) ||
      typeof row.tray !== "boolean" ||
      typeof row.proxy !== "boolean" ||
      !Array.isArray(row.liveFiles) ||
      row.liveFiles.length === 0 ||
      !row.liveFiles.every(
        (path) => typeof path === "string" && path.trim().length > 0,
      )
    )
      return false;
    seen.add(row.id);
  }
  return true;
}

export function ToolRegistryPanel({
  settings,
  native,
}: {
  settings: Settings | null;
  native: boolean;
}) {
  const [tools, setTools] = useState<ToolInfo[]>(
    native ? [] : (registry as ToolInfo[]),
  );
  const [loading, setLoading] = useState(native);
  const [failed, setFailed] = useState(false);
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    if (!native) {
      setTools(registry as ToolInfo[]);
      setLoading(false);
      setFailed(false);
      return;
    }
    let cancelled = false;
    setLoading(true);
    setFailed(false);
    void toolRegistryApi
      .list()
      .then((rows) => {
        // Never render a malformed reply as an empty or partial registry.
        if (!isRegistry(rows)) throw new Error("invalid tool registry");
        if (!cancelled) setTools(rows);
      })
      .catch(() => {
        if (!cancelled) setFailed(true);
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [native, attempt]);

  return (
    <section aria-labelledby="settings-tools-heading" tabIndex={-1}>
      <h2 id="settings-tools-heading">工具</h2>
      {native && (
        <Suspense
          fallback={
            <p className="settings-tools-description" role="status">
              正在检测本机工具…
            </p>
          }
        >
          <AboutSection isPortable={false} toolsOnly />
        </Suspense>
      )}
      <details className="settings-tools-description chimera-disclosure is-inline">
        <summary>工具支持范围与配置方式</summary>
        <div className="chimera-disclosure-body">
          <p>
            切换型工具每次使用一条线路；增量型工具可同时启用多条。切换与启停会修改本机配置。
          </p>
          <p>Claude Desktop 提供官方下载入口，需手动安装。</p>
        </div>
      </details>
      {!native && (
        <p className="settings-tools-preview-note" role="status">
          浏览器预览：以下为应用内置的支持工具清单，尚未读取本机安装状态和显示偏好。
        </p>
      )}
      {loading ? (
        <p role="status">正在读取工具注册表…</p>
      ) : failed ? (
        <div role="alert">
          无法读取工具注册表。
          <button
            type="button"
            className="secondary"
            onClick={() => setAttempt((value) => value + 1)}
          >
            重试
          </button>
        </div>
      ) : tools.length === 0 ? (
        <p role="status">工具注册表为空。</p>
      ) : (
        <div className="settings-tools-list">
          {tools.map((tool) => (
            <details key={tool.id} className="settings-tool-row">
              <summary>
                <span
                  className="settings-tool-mark"
                  data-tool={tool.id}
                  aria-hidden="true"
                />
                <b>{toolDisplayNames[tool.id] ?? tool.id}</b>
                <span className="settings-tool-mode">
                  {tool.mode === "switch" ? "切换型" : "增量型"}
                </span>
                <span className="settings-tool-visibility">
                  {!native || !settings
                    ? "偏好未读取"
                    : (settings.visibleApps?.[tool.id] ?? tool.id === "codex")
                      ? "已设为显示"
                      : "未设为显示"}
                </span>
              </summary>
              <div className="settings-tool-details">
                <p>默认配置位置（自定义目录以本机设置为准）</p>
                <ul>
                  {tool.liveFiles.map((path) => (
                    <li key={path}>
                      <code>{path}</code>
                    </li>
                  ))}
                </ul>
                <p>
                  深链：
                  {tool.deeplink === "reject"
                    ? "不支持"
                    : tool.deeplink === "importOnly"
                      ? "仅导入，不激活"
                      : "导入前确认"}{" "}
                  · 托盘：{tool.tray ? "支持" : "不支持"} ·{" "}
                  {tool.id === "claude-desktop"
                    ? "模型映射：启动时单独恢复，使用期间请保持 Chimera 运行"
                    : `启动时恢复接管：${tool.proxy ? "支持" : "不支持"}`}
                </p>
                <p>
                  注册表只描述配置适配范围；显示偏好与线路配置不代表已安装，请以上方安装检测为准。
                </p>
              </div>
            </details>
          ))}
        </div>
      )}
    </section>
  );
}
