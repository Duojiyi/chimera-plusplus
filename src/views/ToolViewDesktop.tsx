import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent,
} from "react";
import {
  ArrowDownToLine,
  Download,
  ExternalLink,
  Loader2,
  Monitor,
  Plus,
  RefreshCw,
  X,
} from "lucide-react";
import { AppGlyph } from "@/components/AppGlyph";
import {
  ProviderLineGrid,
  type LineGridProps,
  type ProviderLineDisplay,
} from "@/components/ProviderLineTable";
import type { ClaudeApiFormat, Provider } from "@/types";
import {
  isOfficialLine,
  providerNeedsRouting,
} from "@/utils/providerCapabilities";
import { toolProviderSummary } from "@/utils/toolProviderConfig";
import { providersApi, type ClaudeDesktopStatus } from "@/lib/api/providers";
import { settingsApi } from "@/lib/api/settings";
import { ClaudeDesktopRouteToggle } from "@/components/proxy/ClaudeDesktopRouteToggle";
import { useLightweightCloseBlocker } from "@/hooks/useLightweightClose";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";
import "./ToolViewDesktop.css";

// Official links published at https://claude.com/download. Keep architectures
// explicit: Windows browser user agents do not reliably distinguish ARM64.
const INSTALLERS = [
  {
    name: "Windows x64",
    detail: "Intel / AMD 处理器",
    url: "https://claude.ai/api/desktop/win32/x64/setup/latest/redirect",
  },
  {
    name: "Windows ARM64",
    detail: "ARM / Snapdragon 处理器",
    url: "https://claude.ai/api/desktop/win32/arm64/setup/latest/redirect",
  },
  {
    name: "macOS",
    detail: "通用安装包 · Apple Silicon / Intel",
    url: "https://claude.ai/api/desktop/darwin/universal/dmg/latest/redirect",
  },
];

const profileProblems: Record<
  NonNullable<ClaudeDesktopStatus["profileIssue"]>,
  string
> = {
  unreadable: "无法读取桌面配置。请先检查 JSON 格式和文件权限，再重新检测。",
  deployment: "桌面客户端的登录模式与所选线路不一致。",
  inactive: "Claude Desktop 没有选中 Chimera 的第三方配置。",
  missing: "所选线路的第三方配置文件缺失。",
  endpoint: "桌面网关地址与所选线路或当前端口不一致。",
  auth: "桌面网关的认证设置与所选线路不一致。",
  models: "桌面模型列表与当前映射不一致。",
  invalid: "所选线路配置不完整，请检查接口地址、密钥和模型。",
};

type DesktopLines = Pick<
  LineGridProps,
  | "providers"
  | "currentId"
  | "toolbarContainer"
  | "readOnly"
  | "switchingId"
  | "deletingProviderId"
  | "onSwitch"
  | "onEdit"
  | "onDelete"
> & {
  keyboardActive: boolean;
  refreshing: boolean;
  onRefresh: () => void;
  onImportingChange: (busy: boolean) => void;
};

const protocols: Record<ClaudeApiFormat, string> = {
  anthropic: "Messages",
  openai_chat: "Chat",
  openai_responses: "Responses",
  gemini_native: "Gemini",
};

// A saved endpoint can include a tenant path, query or user info. The list,
// search and optional latency test should never receive those components.
function desktopOrigin(address: string) {
  try {
    if (!/^https?:\/\//i.test(address)) return;
    const url = new URL(address);
    if (
      (url.protocol === "http:" || url.protocol === "https:") &&
      !url.username &&
      !url.password
    )
      return { origin: url.origin, host: url.host };
  } catch {
    // Imported lines may not have a valid address yet. Keep them editable.
  }
}

function desktopLine(provider: Provider): ProviderLineDisplay {
  const name = provider.name;
  if (isOfficialLine("claude-desktop", provider)) {
    return {
      name,
      official: true,
      source: "客户端登录，无需 API Key",
      model: "官方默认",
      protocol: "",
      routed: false,
      searchText: `${name} 官方入口 官方默认 客户端登录`,
      icon: <AppGlyph app="claude-desktop" size={17} plated plateSize={28} />,
    };
  }
  const summary = toolProviderSummary("claude-desktop", provider);
  const url = desktopOrigin(summary.baseUrl);
  const source = url?.host || "未设置有效地址";
  const routed = providerNeedsRouting("claude-desktop", provider);
  const format = provider.meta?.apiFormat ?? "anthropic";
  const protocol = Object.hasOwn(protocols, format)
    ? protocols[format]
    : "未知协议";
  const routes = Object.values(provider.meta?.claudeDesktopModelRoutes ?? {});
  const models = Array.from(
    new Set(
      routes
        .map((r) => (typeof r?.model === "string" ? r.model.trim() : ""))
        .filter(Boolean),
    ),
  );
  const model =
    models.length > 1
      ? `${models[0]} 等 ${models.length} 个`
      : models[0] || (routed ? "未设置映射" : "自动发现");
  return {
    name,
    official: false,
    source,
    endpoint: url?.origin,
    model,
    protocol,
    routed,
    searchText: [
      name,
      source,
      url?.origin,
      model,
      ...models,
      protocol,
      format === "openai_chat"
        ? "Chat Completions"
        : format === "anthropic"
          ? "Anthropic Messages"
          : "",
      "第三方线路",
      routed ? "本地路由 映射" : "直连",
    ].join(" "),
  };
}

export default function ToolViewDesktop({
  native,
  refreshVersion,
  onChanged,
  onSupported,
  hasOfficialProvider = false,
  activeProviderIsOfficial,
  lines,
}: {
  native: boolean;
  refreshVersion: number;
  onChanged: () => Promise<void>;
  onSupported: (supported: boolean) => void;
  hasOfficialProvider?: boolean;
  activeProviderIsOfficial?: boolean;
  lines?: DesktopLines;
}) {
  const providers = lines?.providers;
  const rows = useMemo(
    () => new Map(providers?.map((p) => [p.id, desktopLine(p)])),
    [providers],
  );
  const [status, setStatus] = useState<ClaudeDesktopStatus | null>(null);
  const [loading, setLoading] = useState(native);
  const [routeRunning, setRouteRunning] = useState<boolean>();
  const [error, setError] = useState("");
  const [actionError, setActionError] = useState("");
  const [notice, setNotice] = useState("");
  const [busy, setBusy] = useState<"import" | "official" | null>(null);
  const [opening, setOpening] = useState(false);
  const [downloadError, setDownloadError] = useState("");
  const [downloadNotice, setDownloadNotice] = useState("");
  const mounted = useRef(false);
  const generation = useRef(0);
  const actionPending = useRef(false);
  const linkPending = useRef(false);

  useLightweightCloseBlocker(busy !== null || opening);

  const load = useCallback(async () => {
    const request = ++generation.current;
    if (!native) {
      setStatus(null);
      setError("");
      setLoading(false);
      onSupported(false);
      return;
    }
    setLoading(true);
    setError("");
    onSupported(false);
    try {
      const next = await providersApi.getClaudeDesktopStatus();
      if (request !== generation.current) return;
      setStatus(next);
      setRouteRunning(next.proxyRunning);
      onSupported(next.supported);
    } catch (cause) {
      if (request !== generation.current) return;
      setError(cause instanceof Error ? cause.message : String(cause));
      setStatus(null);
      onSupported(false);
    } finally {
      if (request === generation.current) setLoading(false);
    }
  }, [native, onSupported]);

  useEffect(() => {
    mounted.current = true;
    void load();
    return () => {
      mounted.current = false;
      generation.current++;
    };
  }, [load, refreshVersion]);

  const act = async (kind: "import" | "official") => {
    if (actionPending.current || !canConfigure) return;
    actionPending.current = true;
    setBusy(kind);
    lines?.onImportingChange(true);
    setActionError("");
    setNotice("");
    try {
      const result =
        kind === "import"
          ? await providersApi.importClaudeDesktopFromClaude()
          : await providersApi.ensureClaudeDesktopOfficialProvider();
      if (!mounted.current) return;
      await onChanged();
      if (!mounted.current) return;
      setNotice(
        kind === "import"
          ? result
            ? `已导入 ${result} 条兼容线路，未切换当前配置。`
            : "没有新增兼容线路。请先在 Claude Code 页面导入本机配置；已存在的线路会跳过。"
          : result
            ? "已添加官方入口，未切换线路，也未执行账号登录。"
            : "官方入口已存在，未切换线路。",
      );
    } catch (cause) {
      if (mounted.current)
        setActionError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      actionPending.current = false;
      if (mounted.current) {
        setBusy(null);
        lines?.onImportingChange(false);
      }
    }
  };

  const openLink = async (
    event: MouseEvent<HTMLAnchorElement>,
    url: string,
  ) => {
    // Browser preview uses a normal link; the native app uses its validated opener.
    if (!native) return;
    event.preventDefault();
    if (linkPending.current) return;
    linkPending.current = true;
    setOpening(true);
    setDownloadError("");
    setDownloadNotice("");
    try {
      await settingsApi.openExternal(url);
      if (mounted.current)
        setDownloadNotice(
          "已在浏览器打开官方链接。请下载安装包并手动运行，完成后返回重新检测。",
        );
    } catch (cause) {
      if (mounted.current)
        setDownloadError(
          cause instanceof Error ? cause.message : String(cause),
        );
    } finally {
      linkPending.current = false;
      if (mounted.current) setOpening(false);
    }
  };

  const installed = Boolean(status?.installationPath);
  const changing = Boolean(
    busy ||
    lines?.switchingId ||
    lines?.deletingProviderId ||
    lines?.refreshing,
  );
  const canConfigure =
    native &&
    !loading &&
    Boolean(status?.supported) &&
    !changing &&
    !lines?.readOnly;
  const installationLabel = !native
    ? "预览模式"
    : loading
      ? "检测中"
      : !status
        ? "状态未知"
        : installed
          ? "已检测到"
          : "未检测到";
  const official = status?.deploymentMode
    ? status.deploymentMode === "official"
    : activeProviderIsOfficial === true;
  const thirdParty = status?.deploymentMode
    ? status.deploymentMode === "thirdParty"
    : status?.configured;
  const needsRoute = status?.mode === "proxy" && !official;
  const problem = status?.profileIssue && profileProblems[status.profileIssue];
  const routeStopped = needsRoute && routeRunning === false;
  const selected = lines && rows.get(lines.currentId);
  // Deployment and the saved line are different facts. In particular, an
  // untouched client needs neither an activation click nor a local proxy.
  const defaultOfficial = Boolean(
    native &&
    !loading &&
    status?.supported &&
    !problem &&
    status.deploymentMode === "official" &&
    !lines?.currentId,
  );

  function describeConnection(): [title: string, description: string] {
    if (!native)
      return [
        "仅桌面端可用",
        "浏览器预览无法读取本机配置。请在桌面应用中管理线路。",
      ];
    if (loading) return ["检测中", "正在读取本机客户端与配置状态…"];
    if (!status) return ["状态未知", "暂时无法确认连接模式，请重新检测。"];
    if (!status.supported)
      return [
        "平台不支持",
        "当前平台不支持 Desktop 第三方配置，相关操作已禁用。",
      ];
    if (
      problem ||
      status.missingRouteMappings ||
      (status.staleRawModels && !official)
    )
      return [
        "配置需要检查",
        selected
          ? `Chimera 已选：${selected.name}`
          : "请先检查本机配置，再选择线路。",
      ];
    if (official)
      return activeProviderIsOfficial === true
        ? ["官方模式", "登录由 Claude Desktop 管理，无需开启本地路由。"]
        : [
            "默认官方模式",
            "直接在 Claude Desktop 中登录即可，无需在这里启用。默认模式不代表已登录。",
          ];
    if (thirdParty && !status.mode)
      return [
        "已配置第三方",
        "检测到本机第三方配置。选择线路前，Chimera 不会修改它。",
      ];
    if (routeStopped)
      return [
        "本地路由未启动",
        selected
          ? `Chimera 已选：${selected.name}`
          : "当前映射线路需要本地路由。",
      ];
    if (thirdParty)
      return [
        selected && !selected.official
          ? `当前线路：${selected.name}`
          : "已配置第三方",
        needsRoute
          ? "通过本地路由转发消息，请保持 Chimera 运行。"
          : "Claude Desktop 直连服务商，无需保持 Chimera 运行。",
      ];
    return ["尚未配置第三方", "选择下方线路即可切换，添加或导入不会自动切换。"];
  }
  const [title, description] = describeConnection();

  const installDialog = (
    <Dialog
      onOpenChange={() => {
        setDownloadError("");
        setDownloadNotice("");
      }}
    >
      <DialogTrigger asChild>
        <Button variant="outline" size="sm">
          <Download size={15} aria-hidden="true" />
          {installed ? "获取官方安装包" : "快速安装"}
        </Button>
      </DialogTrigger>
      <DialogContent className="tool-desktop-install-dialog" zIndex="nested">
        <DialogHeader className="relative pr-14">
          <DialogTitle>快速安装 Claude Desktop</DialogTitle>
          <DialogDescription>
            选择与你的电脑匹配的官方安装包。不会自动安装或启动应用。
          </DialogDescription>
          <DialogClose asChild>
            <Button
              variant="ghost"
              size="icon"
              className="absolute right-3 top-3"
              aria-label="关闭安装指引"
            >
              <X size={18} />
            </Button>
          </DialogClose>
        </DialogHeader>
        <div className="tool-desktop-install-body">
          <ol className="tool-desktop-install-steps">
            <li>选择系统与处理器，使用浏览器下载安装包。</li>
            <li>手动运行安装包，按官方提示完成安装。</li>
            <li>返回此页重新检测，再选择需要的线路。</li>
          </ol>
          <div className="tool-desktop-downloads">
            {INSTALLERS.map((installer) => (
              <a
                key={installer.name}
                href={installer.url}
                target="_blank"
                rel="noopener noreferrer"
                aria-label={`下载 ${installer.name} 官方安装包`}
                aria-disabled={opening || undefined}
                onClick={(event) => void openLink(event, installer.url)}
              >
                <span>
                  <strong>{installer.name}</strong>
                  <small>{installer.detail}</small>
                </span>
                <Download size={18} aria-hidden="true" />
              </a>
            ))}
          </div>
          <p className="tool-desktop-hint">
            不确定 Windows 架构？查看系统「设置 → 系统 → 关于 →
            系统类型」。Linux 暂无官方 Desktop 安装包。
          </p>
          {downloadError && (
            <p className="tool-desktop-feedback" data-tone="error" role="alert">
              无法打开官方链接：{downloadError}
            </p>
          )}
          {downloadNotice && (
            <p className="tool-desktop-feedback" role="status">
              {downloadNotice}
            </p>
          )}
        </div>
        <DialogFooter>
          <Button variant="ghost" asChild>
            <a
              href="https://claude.com/download"
              target="_blank"
              rel="noopener noreferrer"
              aria-disabled={opening || undefined}
              onClick={(event) =>
                void openLink(event, "https://claude.com/download")
              }
            >
              官方下载页
              <ExternalLink size={14} aria-hidden="true" />
            </a>
          </Button>
          <DialogClose asChild>
            <Button
              variant="outline"
              onClick={() => {
                if (native) void load();
              }}
            >
              {native ? "返回并重新检测" : "关闭"}
            </Button>
          </DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
  const retry = (
    <Button
      variant="outline"
      size="sm"
      disabled={!native || loading || changing}
      onClick={() => void load()}
    >
      <RefreshCw
        size={14}
        className={loading ? "animate-spin" : ""}
        aria-hidden="true"
      />
      {loading ? "正在检测…" : "重新检测"}
    </Button>
  );
  const routeToggle =
    native && status?.supported ? (
      <div className="tool-desktop-route-control">
        <div>
          <strong>本地路由</strong>
          {!needsRoute && (
            <p>
              {official
                ? "官方模式无需开启"
                : status.mode === "direct"
                  ? "直连模式无需开启"
                  : "用于模型映射与 API 格式转换"}
            </p>
          )}
        </div>
        <ClaudeDesktopRouteToggle
          disabled={loading || changing}
          required={needsRoute}
          onRunningChange={setRouteRunning}
        />
      </div>
    ) : null;
  const diagnostics = (
    <Dialog>
      <DialogTrigger asChild>
        <button type="button" className="tool-desktop-link">
          <Monitor size={15} aria-hidden="true" />
          客户端与诊断
        </button>
      </DialogTrigger>
      <DialogContent className="tool-desktop-diagnostics">
        <DialogHeader className="relative pr-14">
          <DialogTitle>客户端与诊断</DialogTitle>
          <DialogDescription>
            检测只读取本机配置，不验证账号登录状态或服务额度。
          </DialogDescription>
          <DialogClose asChild>
            <Button
              variant="ghost"
              size="icon"
              className="absolute right-3 top-3"
              aria-label="关闭诊断"
            >
              <X size={18} aria-hidden="true" />
            </Button>
          </DialogClose>
        </DialogHeader>
        <div className="tool-desktop-details">
          {status && (
            <dl>
              <dt>桌面客户端</dt>
              <dd>{installationLabel}</dd>
              <dt>连接模式</dt>
              <dd>
                {official
                  ? "官方登录"
                  : !thirdParty
                    ? "未确认"
                    : problem || !status.mode
                      ? "第三方配置"
                      : needsRoute
                        ? "模型映射"
                        : "直连"}
              </dd>
              {needsRoute && (
                <>
                  <dt>本地路由</dt>
                  <dd>
                    {routeRunning ? "已开启" : "未开启，请返回线路页开启"}
                  </dd>
                </>
              )}
            </dl>
          )}
          {error && (
            <p className="tool-desktop-feedback" data-tone="error" role="alert">
              无法读取 Desktop 状态：{error}
            </p>
          )}
          {problem && (
            <p
              className="tool-desktop-feedback"
              data-tone="warning"
              role="alert"
            >
              {problem}
            </p>
          )}
          {!needsRoute && routeToggle}

          {status && (
            <details className="chimera-disclosure is-inline">
              <summary>程序与配置路径</summary>
              <div className="chimera-disclosure-body">
                <dl>
                  <dt>程序路径</dt>
                  <dd>
                    <code>{status.installationPath || "标准路径未检测到"}</code>
                  </dd>

                  {status.profilePath && (
                    <>
                      <dt>线路配置</dt>
                      <dd>
                        <code>{status.profilePath}</code>
                      </dd>
                    </>
                  )}
                  {status.configLibraryPath && (
                    <>
                      <dt>配置库</dt>
                      <dd>
                        <code>{status.configLibraryPath}</code>
                      </dd>
                    </>
                  )}
                </dl>
                <p className="tool-desktop-hint">
                  只检查标准路径与 Windows
                  应用包。没有检测到时，请核对自定义安装位置。
                </p>
              </div>
            </details>
          )}
          <details className="chimera-disclosure is-inline">
            <summary>切换与兼容性</summary>
            <div className="chimera-disclosure-body tool-desktop-tips">
              <p>
                切换线路会自动保留本地会话。客户端运行时，会先请你确认关闭，再尝试重新打开。
              </p>
              <p>
                如只有 Claude Code 本机配置，请先在 Claude Code
                页面点击「导入本机配置」，再回来导入线路。
              </p>
              <p>
                第三方模式不支持原生 MCP、扩展与 Skills 受管同步。Linux
                不支持写入桌面配置。
              </p>
            </div>
          </details>
        </div>
        <DialogFooter>
          {installDialog}
          {retry}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
  const actions = (
    <div className="tool-desktop-actions">
      {!hasOfficialProvider && (
        <button
          type="button"
          className="tool-desktop-link"
          disabled={!canConfigure}
          onClick={() => void act("official")}
        >
          <Plus size={15} aria-hidden="true" />
          {busy === "official" ? "正在添加…" : "添加官方入口"}
        </button>
      )}
      <button
        type="button"
        className="tool-desktop-link"
        disabled={!canConfigure}
        onClick={() => void act("import")}
      >
        {busy === "import" ? (
          <Loader2 size={15} className="animate-spin" aria-hidden="true" />
        ) : (
          <ArrowDownToLine size={15} aria-hidden="true" />
        )}
        {busy === "import" ? "正在导入…" : "从 Claude Code 导入"}
      </button>
      {lines && (
        <button
          type="button"
          className="tool-desktop-refresh"
          disabled={!native || loading || changing}
          onClick={lines.onRefresh}
          aria-label="刷新线路"
          title="刷新线路与客户端状态"
        >
          <RefreshCw
            size={14}
            aria-hidden="true"
            className={lines.refreshing ? "animate-spin" : ""}
          />
        </button>
      )}
    </div>
  );

  return (
    <>
      <section
        aria-label="Claude Desktop 配置状态"
        className="tool-desktop-panel"
      >
        <div className="tool-desktop-status">
          <div className="tool-desktop-summary">
            <strong title={title}>{title}</strong>
            <p>{description}</p>
          </div>
          {needsRoute && routeToggle}
          <div className="tool-desktop-actions">
            {error
              ? retry
              : (!native || (!loading && status?.supported && !installed)) && (
                  <>
                    <span className="tool-desktop-hint">
                      {native ? (
                        <>
                          客户端<span>未检测到</span>
                        </>
                      ) : (
                        "预览模式"
                      )}
                    </span>
                    {installDialog}
                  </>
                )}
            {diagnostics}
          </div>
        </div>
        {(error || actionError) && (
          <p className="tool-desktop-feedback" data-tone="error" role="alert">
            {error
              ? `无法读取 Desktop 状态：${error}`
              : `线路操作失败：${actionError}`}
          </p>
        )}
        {notice && (
          <p className="tool-desktop-feedback" role="status">
            {notice}
          </p>
        )}
        {!loading && problem && (
          <p className="tool-desktop-feedback" data-tone="warning" role="alert">
            {problem}
            {status?.profileIssue !== "unreadable" &&
              activeProviderIsOfficial !== undefined &&
              " 确认要使用这条线路后，点击「重新应用」。"}
          </p>
        )}
        {!loading && !problem && routeStopped && (
          <p className="tool-desktop-feedback" data-tone="warning" role="alert">
            本地路由未运行，Claude Desktop
            无法转发消息。请开启上方开关，或重新应用当前线路。
          </p>
        )}
        {status?.staleRawModels && !official && (
          <p className="tool-desktop-feedback" data-tone="warning" role="alert">
            模型配置已过期，请重新应用线路。
          </p>
        )}
        {status?.missingRouteMappings && (
          <p className="tool-desktop-feedback" data-tone="warning" role="alert">
            缺少模型路由映射，请检查线路配置。
          </p>
        )}

        {!lines && actions}
      </section>
      {lines && (
        <div className="tool-desktop-lines">
          <ProviderLineGrid
            providers={lines.providers}
            currentId={lines.currentId}
            toolbarContainer={lines.toolbarContainer}
            readOnly={!canConfigure}
            switchingId={lines.switchingId}
            deletingProviderId={lines.deletingProviderId}
            onSwitch={lines.onSwitch}
            onEdit={lines.onEdit}
            onDelete={lines.onDelete}
            rows={rows}
            desktop={{
              actions,
              defaultOfficial,
              keyboardActive: lines.keyboardActive,
            }}
          />
        </div>
      )}
    </>
  );
}
