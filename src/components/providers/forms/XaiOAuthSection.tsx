import React from "react";
import { useTranslation } from "react-i18next";
import {
  AlertTriangle,
  Check,
  Copy,
  ExternalLink,
  Loader2,
  LogOut,
  Plus,
  Sparkles,
  User,
  X,
} from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { useManagedAuthAccountActions } from "./ManagedAuthAccountActions";
import { copyText } from "@/lib/clipboard";
import { isSafeHttpUrl, openSafeExternalUrl } from "@/lib/schemas/provider";
import { useXaiOauth } from "./hooks/useXaiOauth";

interface XaiOAuthSectionProps {
  className?: string;
  selectedAccountId?: string | null;
  onAccountSelect?: (accountId: string | null) => void;
}

export const XaiOAuthSection: React.FC<XaiOAuthSectionProps> = ({
  className,
  selectedAccountId,
  onAccountSelect,
}) => {
  const { t } = useTranslation();
  const [copied, setCopied] = React.useState(false);
  const {
    accounts,
    defaultAccountId,
    hasAnyAccount,
    isAuthenticated,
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
  } = useXaiOauth();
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

  const usableAccounts = accounts.filter((account) => !account.requires_reauth);

  const copyUserCode = async () => {
    if (!deviceCode?.user_code) return;
    await copyText(deviceCode.user_code);
    setCopied(true);
    setTimeout(() => setCopied(false), 2_000);
  };

  return (
    <div className={`space-y-4 ${className ?? ""}`}>
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 rounded-lg border border-border bg-muted/30 px-3 py-2">
        <Label>{t("xaiOauth.authStatus", "xAI OAuth 认证")}</Label>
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
            variant={isAuthenticated ? "default" : "secondary"}
            className={
              isAuthenticated
                ? "bg-green-500 hover:bg-green-600"
                : hasAnyAccount
                  ? "border-amber-500 text-amber-600"
                  : ""
            }
          >
            {isAuthenticated
              ? t("xaiOauth.accountCount", {
                  count: usableAccounts.length,
                  defaultValue: `${usableAccounts.length} 个可用账号`,
                })
              : hasAnyAccount
                ? t("xaiOauth.reauthRequired", "需要重新登录")
                : t("xaiOauth.notAuthenticated", "未认证")}
          </Badge>
        )}
      </div>

      {(accounts.length > 0 || selectionNotListed) && onAccountSelect && (
        <div className="space-y-2">
          <Label className="text-sm text-muted-foreground">
            {t("xaiOauth.selectAccount", "选择账号")}
          </Label>
          <Select
            value={selectedAccountId || "none"}
            onValueChange={(value) =>
              onAccountSelect(value === "none" ? null : value)
            }
          >
            <SelectTrigger
              aria-label={t("managedAuth.lineAccount", "此线路的账号")}
              aria-invalid={missingSelection || undefined}
            >
              <SelectValue
                placeholder={t(
                  "xaiOauth.selectAccountPlaceholder",
                  "选择 xAI 账号",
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
                {t("managedAuth.followGlobalDefault", "此线路跟随全局默认")}
              </SelectItem>
              {accounts.map((account) => (
                <SelectItem
                  key={account.id}
                  value={account.id}
                  disabled={account.requires_reauth}
                >
                  <span className="flex items-center gap-2">
                    {account.requires_reauth ? (
                      <AlertTriangle className="h-4 w-4 text-amber-500" />
                    ) : (
                      <User className="h-4 w-4 text-muted-foreground" />
                    )}
                    {account.login}
                    {account.requires_reauth && (
                      <span className="text-xs text-amber-600">
                        ({t("xaiOauth.expired", "凭据已失效")})
                      </span>
                    )}
                  </span>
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

      {hasAnyAccount && (
        <div className="space-y-2">
          <Label className="text-sm text-muted-foreground">
            {t("xaiOauth.accounts", "xAI 账号")}
          </Label>
          <div className="space-y-1">
            {accounts.map((account) => (
              <div
                key={account.id}
                className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border bg-card p-3"
              >
                <div className="flex min-w-0 flex-wrap items-center gap-2">
                  {account.requires_reauth ? (
                    <AlertTriangle className="h-5 w-5 shrink-0 text-amber-500" />
                  ) : (
                    <User className="h-5 w-5 shrink-0 text-muted-foreground" />
                  )}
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
                  {selectedAccountId === account.id && (
                    <Badge variant="outline" className="text-xs">
                      {t("managedAuth.lineSelection", "此线路已选择")}
                    </Badge>
                  )}
                  {account.requires_reauth && (
                    <Badge
                      variant="outline"
                      className="border-amber-500 text-xs text-amber-600"
                    >
                      {t("xaiOauth.expired", "凭据已失效")}
                    </Badge>
                  )}
                </div>
                <div className="flex items-center gap-1">
                  {!account.requires_reauth &&
                    defaultAccountId !== account.id && (
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        className="h-7 px-2 text-xs"
                        disabled={accountActionPending || isStatusError}
                        onClick={() => actions.setDefault(account.id)}
                      >
                        {t("managedAuth.setGlobalDefault", "设为全局默认")}
                      </Button>
                    )}
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-7 w-7 text-muted-foreground hover:text-red-500"
                    disabled={accountActionPending}
                    onClick={(event) =>
                      actions.confirm(
                        { id: account.id, name: account.login },
                        event.currentTarget,
                      )
                    }
                    aria-label={t(
                      "managedAuth.removeNamed",
                      "移除账号 {{name}}",
                      { name: account.login },
                    )}
                    title={t("xaiOauth.removeAccount", "移除账号")}
                  >
                    <X className="h-4 w-4" />
                  </Button>
                </div>
              </div>
            ))}
          </div>
        </div>
      )}

      {pollingState === "idle" && (
        <Button
          type="button"
          variant="outline"
          className="w-full"
          disabled={isAddingAccount}
          onClick={addAccount}
        >
          {hasAnyAccount ? (
            <Plus className="mr-2 h-4 w-4" />
          ) : (
            <Sparkles className="mr-2 h-4 w-4" />
          )}
          {hasAnyAccount
            ? t("xaiOauth.addOrReauth", "添加账号或重新登录")
            : t("xaiOauth.login", "使用 xAI 登录")}
        </Button>
      )}

      {isPolling && deviceCode && (
        <div className="space-y-3 rounded-lg border bg-muted/50 p-4">
          <div className="flex items-center justify-center gap-2 text-sm text-muted-foreground">
            <Loader2 className="h-4 w-4 animate-spin" />
            {t("xaiOauth.waitingForAuth", "等待 xAI 授权中…")}
          </div>
          <div className="text-center">
            <p className="mb-1 text-xs text-muted-foreground">
              {t("xaiOauth.enterCode", "若浏览器未自动填入，请输入：")}
            </p>
            <div className="flex items-center justify-center gap-2">
              <code className="rounded border bg-background px-4 py-2 font-mono text-2xl font-bold tracking-wider">
                {deviceCode.user_code}
              </code>
              <Button
                type="button"
                size="icon"
                variant="ghost"
                onClick={copyUserCode}
              >
                {copied ? (
                  <Check className="h-4 w-4 text-green-500" />
                ) : (
                  <Copy className="h-4 w-4" />
                )}
              </Button>
            </div>
          </div>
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

      {pollingState === "error" && error && (
        <div className="space-y-2">
          <p className="text-sm text-red-500">{error}</p>
          <div className="flex gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={addAccount}
            >
              {t("xaiOauth.retry", "重试")}
            </Button>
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

      {actions.controls}
      {hasAnyAccount && accounts.length > 1 && (
        <Button
          type="button"
          variant="outline"
          className="w-full text-red-500 hover:text-red-600"
          disabled={accountActionPending}
          onClick={(event) => actions.confirm("all", event.currentTarget)}
        >
          <LogOut className="mr-2 h-4 w-4" />
          {t("xaiOauth.logoutAll", "移除所有 xAI 账号")}
        </Button>
      )}
    </div>
  );
};

export default XaiOAuthSection;
