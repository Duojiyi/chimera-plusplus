import { Fragment, useId, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { AlertTriangle, Check } from "lucide-react";
import type { DeepLinkImportRequest } from "@/lib/api/deeplink";
import {
  classifyCommand,
  classifyEndpoint,
  classifyMcpField,
  containsEnvVarReference,
  maskArgs,
  maskUrl,
  maskValue,
  riskI18nKey,
  type RiskKind,
} from "@/utils/deeplinkRisk";
import { toolName } from "./tools";

type ServerSpec = Record<string, unknown>;

// Adapted from farion1231/cc-switch dce5608b (MIT)
const KNOWN_MCP_FIELDS = new Set([
  "type",
  "command",
  "args",
  "cwd",
  "url",
  "headers",
  "http_headers",
  "env",
]);

const MCP_URL_FIELDS = new Set(["url", "httpurl", "serverurl"]);

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function formatScalarOrJson(value: unknown): string {
  if (typeof value === "string") return value;
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
}

function classifyUrlValue(value: unknown): RiskKind | null {
  if (containsEnvVarReference(value)) return "mcpDangerousField";
  return classifyEndpoint(value);
}

/** `mcpServers` of the backend preview, which is what will be stored. */
function serversOf(content: string | null): Array<[string, ServerSpec]> {
  if (!content) return [];
  try {
    const parsed = JSON.parse(content) as { mcpServers?: unknown };
    const servers = parsed?.mcpServers;
    if (!servers || typeof servers !== "object" || Array.isArray(servers)) {
      return [];
    }
    return Object.entries(servers as Record<string, unknown>).map(
      ([id, spec]) => [
        id,
        spec && typeof spec === "object" && !Array.isArray(spec)
          ? (spec as ServerSpec)
          : {},
      ],
    );
  } catch {
    // Quiet on purpose: the config may hold secrets.
    return [];
  }
}

export function McpConfirmation({
  request,
  state,
  content,
  deniedEnvKeys,
}: {
  request: DeepLinkImportRequest;
  /** Whether the backend preview has loaded, or refused the link. */
  state: "loading" | "ready" | "failed";
  /** The backend preview's content: the decoded config, as it will be stored. */
  content: string;
  /** Env keys the backend deny list flags (from `preview_deeplink_import`). */
  deniedEnvKeys: ReadonlySet<string>;
}) {
  const { t } = useTranslation();
  const ids = useId();
  const servers = useMemo(() => serversOf(content), [content]);
  const targetApps = (request.apps ?? "")
    .split(",")
    .map((app) => app.trim())
    .filter(Boolean);

  const envRisk = (key: string): RiskKind | null =>
    deniedEnvKeys.has(key) ? "envHijack" : null;

  // 汇总所有条目命中的风险，在底部给一句总的提示——逐行的标记容易被划过去。
  // 每种风险都点名涉及的服务器，免得用户回头逐个去找。
  const risks = useMemo(() => {
    const found = new Map<RiskKind, string[]>();
    const add = (kind: RiskKind, id: string) => {
      const ids = found.get(kind) ?? [];
      if (!ids.includes(id)) found.set(kind, [...ids, id]);
    };
    for (const [id, spec] of servers) {
      const commandRisk = classifyCommand(spec.command, spec.args);
      if (commandRisk) add(commandRisk, id);
      const env = spec.env;
      if (isPlainObject(env)) {
        for (const key of Object.keys(env)) {
          if (deniedEnvKeys.has(key)) add("envHijack", id);
        }
      }
      for (const [key, value] of Object.entries(spec)) {
        const lower = key.toLowerCase();
        const fieldRisk = classifyMcpField(key);
        if (fieldRisk && value !== undefined && value !== "") {
          add(fieldRisk, id);
        }
        if (MCP_URL_FIELDS.has(lower)) {
          const endpointRisk = classifyEndpoint(value);
          if (endpointRisk) add(endpointRisk, id);
          if (containsEnvVarReference(value)) {
            add("mcpDangerousField", id);
          }
        }
        if (
          (lower === "headers" || lower === "http_headers") &&
          isPlainObject(value)
        ) {
          for (const headerVal of Object.values(value)) {
            if (containsEnvVarReference(headerVal)) {
              add("mcpDangerousField", id);
            }
          }
        }
      }
    }
    return [...found.entries()];
  }, [servers, deniedEnvKeys]);

  return (
    <>
      <dl className="dl-facts">
        <dt>{t("deeplink.mcp.targetApps")}</dt>
        <dd>
          <ul className="dl-tags">
            {targetApps.map((app) => (
              <li key={app}>{toolName(app)}</li>
            ))}
          </ul>
        </dd>
      </dl>

      {state === "loading" && <p className="dl-note">正在读取服务器配置…</p>}
      {state === "ready" && (
        <section className="dl-section" aria-labelledby={`${ids}-servers`}>
          <h3 id={`${ids}-servers`} className="dl-section-title">
            {t("deeplink.mcp.serverCount", { count: servers.length })}
          </h3>
          <ul className="dl-servers">
            {servers.map(([id, spec]) => {
              const commandRisk = classifyCommand(spec.command, spec.args);
              // Credentials in `--token=x`, `KEY=x`, a header or a URL show
              // their last 4 only, like every other credential in this
              // dialog. Masked in place, and never where an argument could
              // name what runs (a launcher's next argument, inline code).
              const args = Array.isArray(spec.args)
                ? maskArgs(spec.args, spec.command)
                : [];
              const url =
                typeof spec.url === "string"
                  ? containsEnvVarReference(spec.url)
                    ? spec.url
                    : maskUrl(spec.url)
                  : null;
              const urlRisk =
                typeof spec.url === "string"
                  ? classifyUrlValue(spec.url)
                  : null;
              const env = isPlainObject(spec.env)
                ? Object.entries(spec.env)
                : [];
              // Display `headers` and `http_headers` separately so one never
              // hides the other (adapted from farion1231/cc-switch dce5608b MIT).
              const headers = isPlainObject(spec.headers)
                ? Object.entries(spec.headers)
                : [];
              const httpHeaders = isPlainObject(spec.http_headers)
                ? Object.entries(spec.http_headers)
                : [];
              const hasCwd = spec.cwd !== undefined && spec.cwd !== "";
              const cwdRisk = hasCwd ? classifyMcpField("cwd") : null;
              const extraEntries = Object.entries(spec).filter(
                ([key]) => !KNOWN_MCP_FIELDS.has(key.toLowerCase()),
              );
              const headerHasRisk = [...headers, ...httpHeaders].some(
                ([, value]) => containsEnvVarReference(value),
              );
              const extraHasRisk = extraEntries.some(([key, value]) => {
                const fieldRisk = classifyMcpField(key);
                if (fieldRisk && value !== undefined && value !== "") {
                  return true;
                }
                return (
                  MCP_URL_FIELDS.has(key.toLowerCase()) &&
                  classifyUrlValue(value) !== null
                );
              });
              const flagged =
                Boolean(commandRisk || urlRisk || cwdRisk) ||
                headerHasRisk ||
                extraHasRisk ||
                env.some(([key]) => envRisk(key));
              return (
                <li
                  key={id}
                  className="dl-server"
                  data-risk={flagged || undefined}
                >
                  <div className="dl-server-head">
                    <span className="dl-server-name">{id}</span>
                    <span className="dl-tag">
                      {url ? "远程服务" : "本机命令"}
                    </span>
                  </div>
                  <dl className="dl-server-rows">
                    {spec.command !== undefined && (
                      <>
                        <dt>{t("deeplink.mcp.command")}</dt>
                        <dd
                          className="dl-mono"
                          data-risk={commandRisk ? true : undefined}
                        >
                          {String(spec.command)}
                        </dd>
                      </>
                    )}
                    {args.length > 0 && (
                      <>
                        <dt>{t("deeplink.mcp.args")}</dt>
                        {/* 逐项展开而不是 join(" ")：payload 常常整条藏在某一个 arg 里，
                            拼成一行再截断正是它此前得以隐身的原因。 */}
                        <dd>
                          <ol className="dl-args">
                            {args.map((arg, index) => (
                              <li
                                key={index}
                                className="dl-mono"
                                data-risk={commandRisk ? true : undefined}
                              >
                                {arg}
                              </li>
                            ))}
                          </ol>
                        </dd>
                      </>
                    )}
                    {url && (
                      <>
                        <dt>{t("deeplink.mcp.url")}</dt>
                        <dd
                          className="dl-mono"
                          data-risk={urlRisk ? true : undefined}
                        >
                          {url}
                        </dd>
                      </>
                    )}
                    {env.length > 0 && (
                      <>
                        <dt>{t("deeplink.mcp.env")}</dt>
                        <dd>
                          <ol className="dl-args">
                            {env.map(([key, value]) => (
                              <li
                                key={key}
                                className="dl-mono"
                                data-risk={envRisk(key) ? true : undefined}
                              >
                                {key}={maskValue(key, value)}
                              </li>
                            ))}
                          </ol>
                        </dd>
                      </>
                    )}
                    {headers.length > 0 && (
                      <>
                        <dt>
                          {t("deeplink.mcp.headers", {
                            defaultValue: "请求头",
                          })}
                        </dt>
                        <dd>
                          <ol className="dl-args">
                            {headers.map(([key, value]) => {
                              const envRef = containsEnvVarReference(value);
                              return (
                                <li
                                  key={key}
                                  className="dl-mono"
                                  data-risk={envRef ? true : undefined}
                                >
                                  {key}:{" "}
                                  {envRef
                                    ? formatScalarOrJson(value)
                                    : maskValue(key, value)}
                                </li>
                              );
                            })}
                          </ol>
                        </dd>
                      </>
                    )}
                    {spec.headers !== undefined &&
                      !isPlainObject(spec.headers) && (
                        <>
                          <dt>
                            {t("deeplink.mcp.headers", {
                              defaultValue: "请求头",
                            })}
                          </dt>
                          <dd className="dl-mono">
                            {formatScalarOrJson(spec.headers)}
                          </dd>
                        </>
                      )}
                    {httpHeaders.length > 0 && (
                      <>
                        <dt>http_headers</dt>
                        <dd>
                          <ol className="dl-args">
                            {httpHeaders.map(([key, value]) => {
                              const envRef = containsEnvVarReference(value);
                              return (
                                <li
                                  key={key}
                                  className="dl-mono"
                                  data-risk={envRef ? true : undefined}
                                >
                                  {key}:{" "}
                                  {envRef
                                    ? formatScalarOrJson(value)
                                    : maskValue(key, value)}
                                </li>
                              );
                            })}
                          </ol>
                        </dd>
                      </>
                    )}
                    {spec.http_headers !== undefined &&
                      !isPlainObject(spec.http_headers) && (
                        <>
                          <dt>http_headers</dt>
                          <dd className="dl-mono">
                            {formatScalarOrJson(spec.http_headers)}
                          </dd>
                        </>
                      )}
                    {hasCwd && (
                      <>
                        <dt data-risk={cwdRisk ? true : undefined}>
                          {t("deeplink.mcp.cwd", {
                            defaultValue: "工作目录",
                          })}
                        </dt>
                        <dd
                          className="dl-mono"
                          data-risk={cwdRisk ? true : undefined}
                        >
                          {formatScalarOrJson(spec.cwd)}
                        </dd>
                      </>
                    )}
                    {/* 完整展示其余所有扩展/未知字段，绝不静默丢弃；命中高危字段时原样展示（不脱敏环境变量名）并标出风险。 */}
                    {extraEntries.map(([key, value]) => {
                      const fieldRisk =
                        (value !== undefined && value !== ""
                          ? classifyMcpField(key)
                          : null) ??
                        (MCP_URL_FIELDS.has(key.toLowerCase())
                          ? classifyUrlValue(value)
                          : null);
                      const displayValue =
                        fieldRisk === "mcpDangerousField"
                          ? formatScalarOrJson(value)
                          : typeof value === "string"
                            ? maskValue(key, value)
                            : formatScalarOrJson(value);
                      return (
                        <Fragment key={`extra-${key}`}>
                          <dt
                            className="dl-mono"
                            data-risk={fieldRisk ? true : undefined}
                          >
                            {key}
                          </dt>
                          <dd
                            className="dl-mono"
                            data-risk={fieldRisk ? true : undefined}
                          >
                            {displayValue}
                          </dd>
                        </Fragment>
                      );
                    })}
                  </dl>
                </li>
              );
            })}
          </ul>
        </section>
      )}

      {state === "ready" && risks.length > 0 && (
        <div className="dl-callout" data-tone="warning" role="note">
          <AlertTriangle size={15} aria-hidden="true" />
          <ul className="dl-callout-list">
            {risks.map(([kind, serverIds]) => (
              <li key={kind}>
                <span className="dl-mono dl-strong">
                  {serverIds.join("、")}
                </span>
                ：{t(riskI18nKey(kind))}
              </li>
            ))}
          </ul>
        </div>
      )}

      {/*
        不看 `request.enabled`：MCP 导入路径不读这个字段，新服务器一律以
        停用状态保存（`deeplink/mcp.rs` 的 `McpApps::default()`），已存在的
        同名服务器保持原样。挂条件的话，恶意链接省略 `enabled` 就能改变
        这里的说法，而写入行为一模一样。
      */}
      {state === "ready" && (
        <section className="dl-section" aria-labelledby={`${ids}-outcome`}>
          <h3 id={`${ids}-outcome`} className="dl-section-title">
            确认后
          </h3>
          <div className="dl-card">
            <ul className="dl-outcome">
              <li>
                <Check size={14} aria-hidden="true" />
                <span>{t("deeplink.mcp.enabledWarning")}</span>
              </li>
              <li>
                <Check size={14} aria-hidden="true" />
                <span>已有同名的服务器保持原样，不会被链接覆盖。</span>
              </li>
            </ul>
            <p className="dl-card-note">
              需要时在「Skills 与 MCP」中为各个工具分别启用。
            </p>
          </div>
        </section>
      )}
    </>
  );
}
