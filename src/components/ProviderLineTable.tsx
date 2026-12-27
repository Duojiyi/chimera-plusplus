import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from "react";
import { createPortal } from "react-dom";
import {
  Gauge,
  AlertTriangle,
  CircleX,
  LoaderCircle,
  Pencil,
  RefreshCw,
  Search,
  Trash2,
  X,
} from "lucide-react";
import { openDialogCount } from "@/hooks/useDialogFocus";
import type { Provider } from "@/types";
import type { ConnectionState } from "@/chimeraUtils";
import type { CanonicalLine } from "@/data/canonicalData";
import {
  extractCodexBaseUrl,
  extractCodexModelName,
  extractCodexWireApi,
} from "@/utils/providerConfigUtils";
import {
  codexProviderRouting,
  codexRoutingReasonLabels,
  type CodexRouting,
} from "@/utils/codexRouting";
import { vscodeApi, type EndpointLatencyResult } from "@/lib/api/vscode";
import { lineIdentityColor } from "@/components/LineBadge";
import { Skeleton } from "@/components/ui/skeleton";
import "./ProviderLineTable.css";
import "@/theme/v3/lines.css";

const PROTOCOL_LABELS: Record<string, string> = {
  responses: "Responses",
  chat: "Chat",
  openai_responses: "Responses",
  openai_chat: "Chat",
  anthropic: "Anthropic",
  gemini_native: "Gemini",
};

/** Matches the latency readout used on the station signboard. */
const SLOW_LATENCY_MS = 1000;
// Match MAX_SPEEDTEST_URLS in services/speedtest.rs. The backend limits
// concurrency within one batch, so do not launch batches in parallel.
const LATENCY_BATCH_SIZE = 32;

const lineConfig = (provider: Provider) =>
  String(provider.settingsConfig?.config ?? "");

function protocolLabel(provider: Provider, official: boolean): string {
  const raw =
    provider.meta?.apiFormat || extractCodexWireApi(lineConfig(provider)) || "";
  const label = PROTOCOL_LABELS[raw];
  if (!label) return official ? "Responses" : "自动";
  // Design 01: a detected protocol reads "自动 · Chat", a chosen one "Chat".
  return provider.meta?.apiFormatAutoDetected ? `自动 · ${label}` : label;
}

/** The sentence behind the "本地路由" marker. */
export function routingExplanation(routing: CodexRouting): string {
  const reasons = routing.reasons
    .map((reason) => codexRoutingReasonLabels[reason])
    .join("、");
  return `经 Chimera++ 本地路由转发（${reasons}），需保持 Chimera++ 运行。`;
}

type Reading =
  | { kind: "none" }
  | { kind: "checking" }
  | { kind: "ok"; latencyMs: number }
  | { kind: "error"; message: string };

export function ProviderLineLoading() {
  return (
    <section className="provider-page">
      <header className="provider-page-heading">
        <h2>线路</h2>
      </header>
      <div className="provider-table-card">
        <div className="provider-table-cardhead" role="status">
          正在读取线路…
        </div>
        <div className="provider-table" aria-hidden="true">
          {Array.from({ length: 4 }, (_, index) => (
            <div
              className="provider-table-row provider-loading-row"
              key={index}
            >
              <span />
              <Skeleton width={14} height={14} />
              <Skeleton width="72%" />
              <Skeleton width="58%" />
              <Skeleton width="55%" />
              <Skeleton width="68%" />
            </div>
          ))}
        </div>
      </div>
    </section>
  );
}

export interface LineGridProps {
  readOnly?: boolean;
  designSamples?: readonly CanonicalLine[];
  toolbarContainer?: HTMLDivElement | null;
  onManage?: () => void;
  managerTriggerRef?: RefObject<HTMLButtonElement>;
  providers: Provider[];
  currentId: string;
  /** The current line's own connection test, shown on its row too. */
  currentConnection?: ConnectionState;
  switchingId: string | null;
  deletingProviderId: string | null;
  /** Set by the command palette; the table runs one bulk test and clears it. */
  testAllRequested?: boolean;
  onTestAllHandled?: () => void;
  onSwitch: (provider: Provider) => Promise<void>;
  onEdit: (provider: Provider) => void;
  /** Opens a sample draft in the browser preview; never used for a real row. */
  onPreviewDraft?: (provider: Provider) => void;
  onDelete: (provider: Provider) => void;
}

/** Data prepared by the tool that owns the configuration. Only endpoint is
 * sent to the latency check. Never fall back to another tool's extractor. */
export interface ProviderLineDisplay {
  name: string;
  source: string;
  official: boolean;
  endpoint?: string;
  model: string;
  protocol: string;
  routed: boolean;
  searchText: string;
  icon?: ReactNode;
}

export function ProviderLineTable({
  labels,
  ...props
}: LineGridProps & {
  labels: Map<string, { name: string; source: string; official: boolean }>;
}) {
  const { providers } = props;
  const rows = useMemo(() => {
    const result = new Map<string, ProviderLineDisplay>();
    for (const p of providers) {
      const label = labels.get(p.id);
      if (!label) continue;
      const config = lineConfig(p);
      const endpoint = extractCodexBaseUrl(config);
      const model = extractCodexModelName(config);
      result.set(p.id, {
        ...label,
        endpoint: endpoint || undefined,
        model: model || (label.official ? "Codex 默认" : "未设置"),
        searchText: `${label.name} ${p.name} ${endpoint} ${model}`,
        protocol: protocolLabel(p, label.official),
        routed: !label.official && codexProviderRouting(p).routed,
      });
    }
    return result;
  }, [providers, labels]);
  return <ProviderLineGrid {...props} rows={rows} />;
}

export function ProviderLineGrid({
  readOnly = false,
  designSamples,
  toolbarContainer,
  onManage,
  managerTriggerRef,
  providers,
  currentId,
  currentConnection,
  switchingId,
  deletingProviderId,
  rows,
  desktop,
  testAllRequested = false,
  onTestAllHandled,
  onSwitch,
  onEdit,
  onPreviewDraft,
  onDelete,
}: LineGridProps & {
  rows: ReadonlyMap<string, ProviderLineDisplay>;
  desktop?: {
    actions: ReactNode;
    defaultOfficial: boolean;
    keyboardActive: boolean;
  };
}) {
  const [query, setQuery] = useState("");
  const [results, setResults] = useState<Record<string, EndpointLatencyResult>>(
    {},
  );
  const [testing, setTesting] = useState(false);
  const generation = useRef(0);
  const search = useRef<HTMLInputElement>(null);
  useEffect(() => {
    generation.current++;
    setTesting(false);
    setResults({});
    return () => {
      generation.current++;
    };
  }, [providers]);
  useEffect(() => {
    if (desktop?.keyboardActive === false) return;
    const handler = (event: KeyboardEvent) => {
      if (
        openDialogCount() > 0 ||
        event.defaultPrevented ||
        event.isComposing ||
        event.altKey ||
        event.shiftKey
      )
        return;
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "f") {
        event.preventDefault();
        search.current?.focus();
        search.current?.select();
      }
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [desktop?.keyboardActive]);
  const endpoints = providers
    .map((p) => rows.get(p.id)?.endpoint)
    .filter((url): url is string => Boolean(url));
  const testAll = async () => {
    if (readOnly || testing || !endpoints.length) return;
    const token = ++generation.current;
    const targets = [...new Set(endpoints)];
    setTesting(true);
    setResults({});
    try {
      for (let i = 0; i < targets.length; i += LATENCY_BATCH_SIZE) {
        const batch = targets.slice(i, i + LATENCY_BATCH_SIZE);
        let measured: EndpointLatencyResult[];
        try {
          measured = await vscodeApi.testApiEndpoints(batch, {
            timeoutSecs: 12,
          });
        } catch (error) {
          measured = batch.map((url) => ({
            url,
            latency: null,
            error: String(error),
          }));
        }
        if (generation.current !== token) return;
        const next = Object.fromEntries(measured.map((r) => [r.url, r]));
        setResults((previous) => ({ ...previous, ...next }));
      }
    } finally {
      if (generation.current === token) setTesting(false);
    }
  };
  // One run per request, also when React replays effects in development.
  const requestRunning = useRef(false);
  useEffect(() => {
    if (!testAllRequested || requestRunning.current) return;
    requestRunning.current = true;
    onTestAllHandled?.();
    void testAll().finally(() => {
      requestRunning.current = false;
    });
  }, [testAllRequested]);
  const currentEndpoint = rows.get(currentId)?.endpoint;
  const readingFor = (endpoint: string | undefined): Reading => {
    if (!endpoint) return { kind: "none" };
    const result = results[endpoint];
    if (result) {
      if (result.error) return { kind: "error", message: result.error };
      return result.latency != null
        ? { kind: "ok", latencyMs: result.latency }
        : { kind: "none" };
    }
    if (testing) return { kind: "checking" };
    // Latency belongs to the address: rows sharing the current line's address
    // show the signboard's measurement as well.
    if (endpoint !== currentEndpoint || !currentConnection)
      return { kind: "none" };
    if (currentConnection.kind === "checking") return { kind: "checking" };
    if (currentConnection.kind === "error")
      return { kind: "error", message: currentConnection.message };
    if (
      currentConnection.kind === "connected" &&
      currentConnection.latencyMs != null
    )
      return { kind: "ok", latencyMs: currentConnection.latencyMs };
    return { kind: "none" };
  };
  const term = query.trim().toLowerCase();
  const filtered = providers.filter((p) =>
    rows.get(p.id)?.searchText.toLowerCase().includes(term),
  );
  const clearFilter = () => {
    setQuery("");
    search.current?.focus();
  };
  const toolbar = (
    <div className="provider-table-tools">
      <div className="provider-table-search">
        <Search size={14} aria-hidden="true" />
        <input
          ref={search}
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Escape" && !e.nativeEvent.isComposing && query) {
              e.preventDefault();
              e.stopPropagation();
              clearFilter();
            }
          }}
          autoComplete="off"
          spellCheck={false}
          placeholder="筛选线路"
          aria-label="筛选线路"
        />
        {query ? (
          <button
            type="button"
            className="provider-search-clear"
            aria-label="清空筛选框"
            title="清空筛选 (Esc)"
            onClick={clearFilter}
          >
            <X size={14} aria-hidden="true" />
          </button>
        ) : (
          <kbd>Ctrl F</kbd>
        )}
      </div>
      <button
        type="button"
        onClick={() => void testAll()}
        disabled={readOnly || testing || !endpoints.length}
        title={
          !endpoints.length
            ? "没有填写请求地址的线路可测速"
            : desktop
              ? "只测服务地址响应时间，不验证密钥或模型"
              : undefined
        }
      >
        {testing ? (
          <RefreshCw size={14} className="spin" aria-hidden="true" />
        ) : (
          <Gauge size={14} aria-hidden="true" />
        )}
        {testing ? "测速中…" : "全部测速"}
      </button>
    </div>
  );

  return (
    <>
      {toolbarContainer ? createPortal(toolbar, toolbarContainer) : toolbar}
      {/* Keep the tool's management actions visible even when a filter has no matches. */}
      <section
        className="provider-table-card"
        aria-label={desktop ? "Claude Desktop 线路列表" : "全部线路"}
      >
        <div className="provider-table-cardhead">
          <span
            className="provider-table-cardtitle"
            aria-live="polite"
            aria-atomic="true"
          >
            {term ? "筛选结果" : "全部线路"}
            <span>
              {term
                ? `${filtered.length} / ${providers.length}`
                : providers.length}
            </span>
          </span>
          {desktop
            ? desktop.actions
            : (onManage || readOnly) && (
                <button
                  type="button"
                  ref={managerTriggerRef}
                  onClick={readOnly ? undefined : onManage}
                  disabled={readOnly}
                  className="provider-group-manage"
                  aria-label="管理线路"
                >
                  管理线路 <span aria-hidden="true">→</span>
                </button>
              )}
        </div>
        <div
          className="provider-table"
          role="table"
          aria-label={desktop ? "Claude Desktop 线路" : "线路切换"}
        >
          <div className="provider-table-row provider-table-head" role="row">
            <span role="columnheader" aria-label="状态" />
            <span role="columnheader" aria-label="线路色" />
            <span role="columnheader">线路</span>
            <span role="columnheader">模型</span>
            <span role="columnheader" className="provider-col-latency">
              延迟
            </span>
            <span role="columnheader" className="provider-actions-heading">
              操作
            </span>
          </div>
          {[true, false].map((official) => {
            const group = filtered.filter(
              (p) => rows.get(p.id)?.official === official,
            );
            if (!group.length) return null;
            return (
              <div role="rowgroup" key={String(official)}>
                <div role="row">
                  <div
                    role="cell"
                    aria-colspan={6}
                    className="provider-table-group"
                  >
                    {official
                      ? desktop
                        ? "官方入口"
                        : "官方账号"
                      : "第三方线路"}
                    <span>{group.length}</span>
                  </div>
                </div>
                {group.map((p) => {
                  const label = rows.get(p.id)!;
                  const sample = readOnly
                    ? designSamples?.find((line) => line.id === p.id)
                    : undefined;
                  const editLine = readOnly
                    ? sample &&
                      import.meta.env.DEV &&
                      !("__TAURI_INTERNALS__" in window)
                      ? onPreviewDraft
                      : undefined
                    : onEdit;
                  const { endpoint, model, routed } = label;
                  const reading = readingFor(endpoint);
                  const active = p.id === currentId;
                  const isDefault = desktop?.defaultOfficial && official;
                  const protocol = sample?.protocol ?? label.protocol;
                  const busy = Boolean(switchingId || deletingProviderId);
                  return (
                    <div
                      className={`provider-table-row${active ? " is-current" : ""}${official ? " is-official" : ""}`}
                      role="row"
                      aria-current={active ? "true" : undefined}
                      key={p.id}
                    >
                      <span role="cell" className="provider-row-indicator" />
                      <span
                        role="cell"
                        className="provider-row-swatch"
                        aria-label={label.name}
                        style={
                          {
                            "--line-color": official
                              ? "var(--text-3)"
                              : lineIdentityColor(p),
                          } as React.CSSProperties
                        }
                      >
                        {label.icon ?? (
                          <span aria-hidden="true" data-route-monogram="">
                            <span aria-hidden="true">
                              {Array.from(p.name.trim() || "线")[0]}
                            </span>
                          </span>
                        )}
                      </span>
                      <span role="cell">
                        <button
                          type="button"
                          className="provider-row-name"
                          aria-label={`${label.name}，${label.source}${active ? (desktop ? "，已选线路" : "，当前线路") : ""}`}
                          // Reading a name is not a request to switch: it opens
                          // the line for editing. Switching is the row's own button.
                          onClick={() => editLine?.(p)}
                          disabled={!editLine || busy || official}
                        >
                          {desktop && active ? (
                            <span className="provider-selected-name">
                              <b title={label.name}>{label.name}</b>
                              <span>已选</span>
                            </span>
                          ) : (
                            <b title={label.name}>{label.name}</b>
                          )}
                          <small
                            className={
                              sample?.expired
                                ? "is-expired"
                                : sample?.timeout
                                  ? "is-timeout"
                                  : official
                                    ? "is-account"
                                    : undefined
                            }
                            title={
                              desktop
                                ? label.source
                                : `${official ? "ChatGPT 登录" : "API 密钥"} · ${protocol}`
                            }
                          >
                            {desktop
                              ? label.source
                              : (sample?.sub ??
                                (endpoint?.replace(/^https?:\/\//, "") ||
                                  label.source))}
                            {!official && (routed || desktop) && (
                              <span className="provider-route-inline">
                                {routed ? " · 本地路由" : " · 直连"}
                              </span>
                            )}
                          </small>
                        </button>
                      </span>
                      <span
                        data-route-model=""
                        role="cell"
                        className="provider-row-model"
                      >
                        <code title={model}>{model}</code>
                        {protocol && <small title={protocol}>{protocol}</small>}
                      </span>
                      <span
                        role="cell"
                        className="provider-row-latency"
                        title={
                          reading.kind === "error" ? reading.message : undefined
                        }
                      >
                        {sample ? (
                          sample.expired || sample.latencyMs === null ? (
                            <span className="provider-latency-muted">—</span>
                          ) : (
                            <span
                              className={`provider-sample-latency ${sample.timeout ? "is-timeout" : ""}`}
                            >
                              {sample.isSlow && (
                                <AlertTriangle size={12} className="is-slow" />
                              )}
                              {sample.timeout ? (
                                <CircleX size={12} />
                              ) : (
                                `${sample.latencyMs} ms`
                              )}
                              <strong
                                className={
                                  sample.latencyGrade === "快"
                                    ? "is-fast"
                                    : sample.latencyGrade === "慢"
                                      ? "is-slow"
                                      : ""
                                }
                              >
                                {sample.latencyGrade}
                              </strong>
                              {sample.timeout && <RefreshCw size={12} />}
                            </span>
                          )
                        ) : reading.kind === "checking" ? (
                          <span className="provider-latency-muted">测速中</span>
                        ) : reading.kind === "error" ? (
                          <span className="is-timeout">失败</span>
                        ) : reading.kind === "ok" ? (
                          <>
                            <span>{`${reading.latencyMs} ms`}</span>
                            {reading.latencyMs >= SLOW_LATENCY_MS && (
                              <strong className="is-slow"> 慢</strong>
                            )}
                          </>
                        ) : (
                          <span className="provider-latency-muted">—</span>
                        )}
                      </span>
                      <span role="cell" className="provider-row-actions">
                        {isDefault || (active && !desktop) ? (
                          <span className="provider-current-tag">
                            {isDefault ? "默认" : "当前"}
                          </span>
                        ) : (
                          <button
                            type="button"
                            onClick={() => void onSwitch(p)}
                            disabled={readOnly || busy}
                            aria-label={
                              desktop
                                ? switchingId === p.id
                                  ? "正在应用线路"
                                  : undefined
                                : sample?.expired
                                  ? `重新登录${label.name}`
                                  : `切换到${label.name}`
                            }
                            aria-description={desktop ? label.name : undefined}
                            aria-busy={switchingId === p.id || undefined}
                          >
                            {switchingId === p.id ? (
                              <LoaderCircle size={14} className="spin" />
                            ) : active && desktop ? (
                              "重新应用"
                            ) : sample?.expired ? (
                              "重新登录"
                            ) : (
                              "切换"
                            )}
                          </button>
                        )}
                        {!official && (
                          <>
                            <button
                              type="button"
                              className="provider-row-edit"
                              onClick={() => editLine?.(p)}
                              disabled={!editLine || busy}
                              aria-label={`编辑${label.name}`}
                              title="编辑线路"
                            >
                              <Pencil size={14} />
                            </button>
                            <button
                              type="button"
                              className="provider-row-delete"
                              onClick={() => onDelete(p)}
                              disabled={readOnly || busy || active}
                              aria-label={`删除${label.name}`}
                              title={
                                active
                                  ? "当前线路正在使用，请先切换到其他线路"
                                  : "删除线路"
                              }
                            >
                              <Trash2 size={14} />
                            </button>
                          </>
                        )}
                      </span>
                    </div>
                  );
                })}
              </div>
            );
          })}
          {!filtered.length && (
            <div className="provider-table-empty">
              <p>没有匹配的线路。</p>
              <button type="button" onClick={clearFilter}>
                清除筛选
              </button>
            </div>
          )}
        </div>
      </section>
    </>
  );
}
