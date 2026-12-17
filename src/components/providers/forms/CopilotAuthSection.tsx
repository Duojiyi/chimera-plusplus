import React from "react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Label } from "@/components/ui/label";
import { Input } from "@/components/ui/input";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  Loader2,
  Github,
  LogOut,
  Copy,
  Check,
  ExternalLink,
  Plus,
  X,
  User,
} from "lucide-react";
import { useCopilotAuth } from "./hooks/useCopilotAuth";
import { useManagedAuthAccountActions } from "./ManagedAuthAccountActions";
import { copyText } from "@/lib/clipboard";
import { isSafeHttpUrl, openSafeExternalUrl } from "@/lib/schemas/provider";
import type { GitHubAccount } from "@/lib/api";

interface CopilotAuthSectionProps {
  className?: string;
  /** 当前选中的 GitHub 账号 ID */
  selectedAccountId?: string | null;
  /** 账号选择回调 */
  onAccountSelect?: (accountId: string | null) => void;
}

/**
 * Copilot OAuth 认证区块
 *
 * 显示 GitHub Copilot 的认证状态，支持多账号管理和选择。
 */
export const CopilotAuthSection: React.FC<CopilotAuthSectionProps> = ({
  className,
  selectedAccountId,
  onAccountSelect,
}) => {
  const { t } = useTranslation();
  const [copied, setCopied] = React.useState(false);
  const [deploymentType, setDeploymentType] = React.useState<
    "github.com" | "enterprise"
  >("github.com");
  const [enterpriseDomain, setEnterpriseDomain] = React.useState("");

  // 根据部署类型计算实际的 GitHub 域名
  const effectiveGithubDomain =
    deploymentType === "enterprise" && enterpriseDomain.trim()
      ? enterpriseDomain
          .trim()
          .replace(/^https?:\/\//, "")
          .replace(/\/$/, "")
      : undefined;

  const {
    accounts,
    defaultAccountId,
    migrationError,
    hasAnyAccount,
    pollingState,
    deviceCode,
    error,
    isPolling,
    isAddingAccount,
    isRemovingAccount,
    isLoadingStatus,
    isStatusError,
    authStatus,
    isSettingDefaultAccount,
    addAccount,
    removeAccountAsync,
    setDefaultAccountAsync,
    cancelAuth,
    logoutAsync,
    refetchStatus,
  } = useCopilotAuth(effectiveGithubDomain);
  const actions = useManagedAuthAccountActions({
    removeAccountAsync,
    setDefaultAccountAsync,
    logoutAsync,
    refreshStatus: async () => {
      await refetchStatus({ throwOnError: true });
    },
    statusReadFailed: isStatusError,
  });
  const selectionNotListed =
    Boolean(selectedAccountId) &&
    !accounts.some((account) => account.id === selectedAccountId);
  const missingSelection =
    selectionNotListed &&
    Boolean(authStatus) &&
    !isLoadingStatus &&
    !isStatusError;
  const selectionLabel = missingSelection
    ? t("managedAuth.unavailableBinding", "原绑定账号已不可用")
    : t("managedAuth.unverifiedBinding", "原绑定账号待确认");
  const accountActionPending =
    actions.pending || isRemovingAccount || isSettingDefaultAccount;

  // 复制用户码
  const copyUserCode = async () => {
    if (deviceCode?.user_code) {
      await copyText(deviceCode.user_code);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    }
  };

  // 处理账号选择
  const handleAccountSelect = (value: string) => {
    onAccountSelect?.(value === "none" ? null : value);
  };

  // 渲染账号头像
  const renderAvatar = (account: GitHubAccount) => {
    return <CopilotAccountAvatar account={account} />;
  };

  return (
    <div className={`space-y-4 ${className || ""}`}>
      {/* 认证状态标题 */}
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 rounded-lg border border-border bg-muted/30 px-3 py-2">
        <Label>{t("copilot.authStatus", "GitHub Copilot 认证")}</Label>
        {isStatusError || isLoadingStatus || !authStatus ? (
          <Badge variant="secondary">
            {authStatus
              ? t(
                  "managedAuth.staleCount",
                  "上次列表：{{total}} 个账号，状态待确认",
                  { total: accounts.length },
                )
              : t("managedAuth.unknown", "账号状态待确认")}
          </Badge>
        ) : (
          <Badge
            variant={hasAnyAccount ? "default" : "secondary"}
            className={hasAnyAccount ? "bg-green-500 hover:bg-green-600" : ""}
          >
            {hasAnyAccount
              ? t("copilot.accountCount", {
                  count: accounts.length,
                  defaultValue: `${accounts.length} 个账号`,
                })
              : t("copilot.notAuthenticated", "未认证")}
          </Badge>
        )}
      </div>

      {/* GitHub 部署类型选择 */}
      <div className="space-y-2">
        <Label className="text-sm text-muted-foreground">
          {t("copilot.deploymentType", "GitHub 部署类型")}
        </Label>
        <Select
          value={deploymentType}
          onValueChange={(v) =>
            setDeploymentType(v as "github.com" | "enterprise")
          }
        >
          <SelectTrigger>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="github.com">
              {t("copilot.deploymentGitHubCom", "GitHub.com")}
            </SelectItem>
            <SelectItem value="enterprise">
              {t("copilot.deploymentEnterprise", "GitHub Enterprise Server")}
            </SelectItem>
          </SelectContent>
        </Select>
        {deploymentType === "enterprise" && (
          <Input
            placeholder={t(
              "copilot.enterpriseDomainPlaceholder",
              "例如：company.ghe.com",
            )}
            value={enterpriseDomain}
            onChange={(e) => setEnterpriseDomain(e.target.value)}
          />
        )}
      </div>

      {migrationError && (
        <p className="text-sm text-amber-600 dark:text-amber-400">
          {t("copilot.migrationFailed", {
            error: migrationError,
            defaultValue: `旧认证数据迁移失败：${migrationError}`,
          })}
        </p>
      )}

      {/* 账号选择器（有账号时显示） */}
      {(accounts.length > 0 || selectionNotListed) && onAccountSelect && (
        <div className="space-y-2">
          <Label className="text-sm text-muted-foreground">
            {t("copilot.selectAccount", "选择账号")}
          </Label>
          <Select
            value={selectedAccountId || "none"}
            onValueChange={handleAccountSelect}
          >
            <SelectTrigger
              aria-label={t("managedAuth.lineAccount", "此线路的账号")}
              aria-invalid={missingSelection || undefined}
            >
              <SelectValue
                placeholder={t(
                  "copilot.selectAccountPlaceholder",
                  "选择一个 GitHub 账号",
                )}
              />
            </SelectTrigger>
            <SelectContent>
              {selectionNotListed && selectedAccountId && (
                <SelectItem value={selectedAccountId} disabled>
                  {selectionLabel}
                </SelectItem>
              )}
              <SelectItem value="none">
                <span className="text-muted-foreground">
                  {t("managedAuth.followGlobalDefault", "此线路跟随全局默认")}
                </span>
              </SelectItem>
              {accounts.map((account) => (
                <SelectItem key={account.id} value={account.id}>
                  <div className="flex items-center gap-2">
                    {renderAvatar(account)}
                    <span>{account.login}</span>
                  </div>
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          {missingSelection && (
            <p className="text-sm text-destructive" role="status">
              {t(
                "managedAuth.selectReplacement",
                "请为此线路重新选择账号，或明确选择跟随全局默认后再保存。",
              )}
            </p>
          )}
        </div>
      )}

      {/* 已登录账号列表 */}
      {hasAnyAccount && (
        <div className="space-y-2">
          <Label className="text-sm text-muted-foreground">
            {t("copilot.loggedInAccounts", "已登录账号")}
          </Label>
          <div className="space-y-1">
            {accounts.map((account) => (
              <div
                key={account.id}
                className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border bg-card p-3"
              >
                <div className="flex min-w-0 flex-wrap items-center gap-2">
                  {renderAvatar(account)}
                  <span className="break-all text-sm font-medium">
                    {account.login}
                  </span>
                  {!isStatusError &&
                    !accountActionPending &&
                    defaultAccountId === account.id && (
                      <Badge variant="secondary" className="text-xs">
                        {t("managedAuth.globalDefault", "全局默认")}
                      </Badge>
                    )}
                  {account.github_domain &&
                    account.github_domain !== "github.com" && (
                      <Badge variant="outline" className="text-xs">
                        {account.github_domain}
                      </Badge>
                    )}
                  {selectedAccountId === account.id && (
                    <Badge variant="outline" className="text-xs">
                      {t("managedAuth.lineSelection", "此线路已选择")}
                    </Badge>
                  )}
                </div>
                <div className="flex items-center gap-1">
                  {defaultAccountId !== account.id && (
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      className="h-7 px-2 text-xs text-muted-foreground"
                      onClick={() => actions.setDefault(account.id)}
                      disabled={accountActionPending || isStatusError}
                    >
                      {t("managedAuth.setGlobalDefault", "设为全局默认")}
                    </Button>
                  )}
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-7 w-7 text-muted-foreground hover:text-red-500"
                    onClick={(event) =>
                      actions.confirm(
                        {
                          id: account.id,
                          name:
                            account.github_domain &&
                            account.github_domain !== "github.com"
                              ? account.login +
                                " (" +
                                account.github_domain +
                                ")"
                              : account.login,
                        },
                        event.currentTarget,
                      )
                    }
                    disabled={accountActionPending}
                    aria-label={t(
                      "managedAuth.removeNamed",
                      "移除账号 {{name}}",
                      {
                        name:
                          account.github_domain &&
                          account.github_domain !== "github.com"
                            ? account.login + " (" + account.github_domain + ")"
                            : account.login,
                      },
                    )}
                    title={t("copilot.removeAccount", "移除账号")}
                  >
                    <X className="h-4 w-4" />
                  </Button>
                </div>
              </div>
            ))}
          </div>
        </div>
      )}

      {/* 未认证状态 - 登录按钮 */}
      {!hasAnyAccount && pollingState === "idle" && (
        <Button
          type="button"
          onClick={addAccount}
          className="w-full"
          variant="outline"
          disabled={deploymentType === "enterprise" && !enterpriseDomain.trim()}
        >
          <Github className="mr-2 h-4 w-4" />
          {t("copilot.loginWithGitHub", "使用 GitHub 登录")}
        </Button>
      )}

      {/* 已有账号 - 添加更多账号按钮 */}
      {hasAnyAccount && pollingState === "idle" && (
        <Button
          type="button"
          onClick={addAccount}
          className="w-full"
          variant="outline"
          disabled={
            isAddingAccount ||
            (deploymentType === "enterprise" && !enterpriseDomain.trim())
          }
        >
          <Plus className="mr-2 h-4 w-4" />
          {t("copilot.addAnotherAccount", "添加其他账号")}
        </Button>
      )}

      {/* 轮询中状态 */}
      {isPolling && deviceCode && (
        <div className="space-y-3 p-4 rounded-lg border border-border bg-muted/50">
          <div className="flex items-center justify-center gap-2 text-sm text-muted-foreground">
            <Loader2 className="h-4 w-4 animate-spin" />
            {t("copilot.waitingForAuth", "等待授权中...")}
          </div>

          {/* 用户码 */}
          <div className="text-center">
            <p className="text-xs text-muted-foreground mb-1">
              {t("copilot.enterCode", "在浏览器中输入以下代码：")}
            </p>
            <div className="flex items-center justify-center gap-2">
              <code className="text-2xl font-mono font-bold tracking-wider bg-background px-4 py-2 rounded border">
                {deviceCode.user_code}
              </code>
              <Button
                type="button"
                size="icon"
                variant="ghost"
                onClick={copyUserCode}
                title={t("copilot.copyCode", "复制代码")}
              >
                {copied ? (
                  <Check className="h-4 w-4 text-green-500" />
                ) : (
                  <Copy className="h-4 w-4" />
                )}
              </Button>
            </div>
          </div>

          {/* 验证链接 */}
          {isSafeHttpUrl(deviceCode.verification_uri) && (
            <div className="text-center">
              <button
                type="button"
                onClick={() => {
                  void openSafeExternalUrl(deviceCode.verification_uri);
                }}
                className="inline-flex items-center gap-1 text-sm text-blue-500 hover:underline"
              >
                {deviceCode.verification_uri}
                <ExternalLink className="h-3 w-3" />
              </button>
            </div>
          )}

          {/* 取消按钮 */}
          <div className="text-center">
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={cancelAuth}
            >
              {t("common.cancel", "取消")}
            </Button>
          </div>
        </div>
      )}

      {/* 错误状态 */}
      {pollingState === "error" && error && (
        <div className="space-y-2">
          <p className="text-sm text-red-500">{error}</p>
          <div className="flex gap-2">
            <Button
              type="button"
              onClick={addAccount}
              variant="outline"
              size="sm"
            >
              {t("copilot.retry", "重试")}
            </Button>
            <Button
              type="button"
              onClick={cancelAuth}
              variant="ghost"
              size="sm"
            >
              {t("common.cancel", "取消")}
            </Button>
          </div>
        </div>
      )}

      {/* 注销所有账号按钮 */}
      {actions.controls}
      {hasAnyAccount && accounts.length > 1 && (
        <Button
          type="button"
          variant="outline"
          disabled={accountActionPending}
          onClick={(event) => actions.confirm("all", event.currentTarget)}
          className="w-full text-red-500 hover:text-red-600 hover:bg-red-50 dark:hover:bg-red-950"
        >
          <LogOut className="mr-2 h-4 w-4" />
          {t("copilot.logoutAll", "注销所有账号")}
        </Button>
      )}
    </div>
  );
};

const CopilotAccountAvatar: React.FC<{ account: GitHubAccount }> = ({
  account,
}) => {
  const [failed, setFailed] = React.useState(false);

  if (!account.avatar_url || failed) {
    return <User className="h-5 w-5 text-muted-foreground" />;
  }

  return (
    <img
      src={account.avatar_url}
      alt={account.login}
      className="h-5 w-5 rounded-full"
      loading="lazy"
      referrerPolicy="no-referrer"
      onError={() => setFailed(true)}
    />
  );
};

export default CopilotAuthSection;
