/**
 * 故障转移队列管理组件
 *
 * 允许用户管理代理模式下的故障转移队列，支持：
 * - 添加/移除供应商
 * - 队列顺序基于首页供应商列表的 sort_index
 */

import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { Plus, Trash2, Loader2, AlertTriangle } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Switch } from "@/components/ui/switch";
import { Alert, AlertDescription } from "@/components/ui/alert";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { cn } from "@/lib/utils";
import type { FailoverQueueItem } from "@/types/proxy";
import type { AppId } from "@/lib/api";
import {
  useFailoverQueue,
  useAvailableProvidersForFailover,
  useAddToFailoverQueue,
  useRemoveFromFailoverQueue,
  useAutoFailoverEnabled,
  useSetAutoFailoverEnabled,
} from "@/lib/query/failover";

interface FailoverQueueManagerProps {
  appType: AppId;
  disabled?: boolean;
}

export function FailoverQueueManager({
  appType,
  disabled = false,
}: FailoverQueueManagerProps) {
  const { t } = useTranslation();
  const [selectedProviderId, setSelectedProviderId] = useState<string>("");

  // 故障转移开关状态（每个应用独立）
  const flag = useAutoFailoverEnabled(appType);
  const isFailoverEnabled = flag.data;
  const setFailoverEnabled = useSetAutoFailoverEnabled();

  // 查询数据
  const queueQuery = useFailoverQueue(appType);
  const { data: queue } = queueQuery;
  const available = useAvailableProvidersForFailover(appType);
  const availableProviders = available.data;

  // Mutations
  const addToQueue = useAddToFailoverQueue();
  const removeFromQueue = useRemoveFromFailoverQueue();

  const busy =
    flag.isFetching ||
    queueQuery.isFetching ||
    setFailoverEnabled.isPending ||
    addToQueue.isPending ||
    removeFromQueue.isPending;
  const canAdd =
    !disabled &&
    !busy &&
    !available.isFetching &&
    !available.isError &&
    availableProviders?.some((provider) => provider.id === selectedProviderId);

  // 切换故障转移开关
  const handleToggleFailover = (enabled: boolean) => {
    setFailoverEnabled.mutate({ appType, enabled });
  };

  // 添加供应商到队列
  const handleAddProvider = async () => {
    if (!canAdd) return;

    try {
      await addToQueue.mutateAsync({
        appType,
        providerId: selectedProviderId,
      });
      setSelectedProviderId("");
      toast.success(
        t("proxy.failoverQueue.addSuccess", "已添加到故障转移队列"),
        { closeButton: true },
      );
    } catch (error) {
      toast.error(
        t("proxy.failoverQueue.addFailed", "添加失败") + ": " + String(error),
      );
    }
  };

  // 从队列移除供应商
  const handleRemoveProvider = async (providerId: string) => {
    try {
      await removeFromQueue.mutateAsync({ appType, providerId });
      toast.success(
        t("proxy.failoverQueue.removeSuccess", "已从故障转移队列移除"),
        { closeButton: true },
      );
    } catch (error) {
      toast.error(
        t("proxy.failoverQueue.removeFailed", "移除失败") +
          ": " +
          String(error),
      );
    }
  };

  const failed = flag.isError ? flag : queueQuery.isError ? queueQuery : null;
  if (failed) {
    return (
      <Alert variant="destructive">
        <AlertTriangle className="h-4 w-4" />
        <AlertDescription>
          {String(failed.error)}{" "}
          <button type="button" onClick={() => void failed.refetch()}>
            {t("common.refresh")}
          </button>
        </AlertDescription>
      </Alert>
    );
  }
  if (flag.isPending || queueQuery.isPending) {
    return <p role="status">{t("common.loading")}</p>;
  }

  return (
    <div className="space-y-4">
      {/* 自动故障转移开关 */}
      <div className="flex items-center justify-between p-4 rounded-lg bg-muted/50 border border-border/50">
        <div className="space-y-0.5">
          <div className="flex items-center gap-2">
            <span className="text-sm font-medium">
              {t("proxy.failover.autoSwitch", {
                defaultValue: "自动故障转移",
              })}
            </span>
            {isFailoverEnabled && (
              <span className="px-2 py-0.5 text-xs rounded-full bg-primary/15 text-primary">
                {t("common.enabled", { defaultValue: "已开启" })}
              </span>
            )}
          </div>
          <p className="text-xs text-muted-foreground">
            {t("proxy.failover.autoSwitchDescription", {
              defaultValue:
                "开启后将立即切换到队列 P1，并在请求失败时自动切换到队列中的下一个供应商",
            })}
          </p>
        </div>
        <Switch
          aria-label={t("proxy.failover.autoSwitch", {
            defaultValue: "启用自动故障转移",
          })}
          checked={isFailoverEnabled}
          onCheckedChange={handleToggleFailover}
          disabled={disabled || busy}
        />
      </div>

      {/* 添加供应商 */}
      {!disabled &&
        (available.isError ? (
          <p role="alert">
            {String(available.error)}{" "}
            <button type="button" onClick={() => void available.refetch()}>
              {t("common.refresh")}
            </button>
          </p>
        ) : (
          <div className="flex items-center gap-2">
            <Select
              value={selectedProviderId}
              onValueChange={setSelectedProviderId}
              disabled={busy || available.isFetching}
            >
              <SelectTrigger className="flex-1">
                <SelectValue
                  placeholder={t(
                    "proxy.failoverQueue.selectProvider",
                    "选择供应商添加到队列",
                  )}
                />
              </SelectTrigger>
              <SelectContent>
                {availableProviders?.map((provider) => (
                  <SelectItem key={provider.id} value={provider.id}>
                    {provider.name}
                    {provider.notes && (
                      <span className="ml-1 text-xs text-muted-foreground">
                        ({provider.notes})
                      </span>
                    )}
                  </SelectItem>
                ))}
                {(!availableProviders || availableProviders.length === 0) && (
                  <div className="px-2 py-4 text-center text-sm text-muted-foreground">
                    {t(
                      "proxy.failoverQueue.noAvailableProviders",
                      "没有可添加的供应商",
                    )}
                  </div>
                )}
              </SelectContent>
            </Select>
            <Button
              onClick={handleAddProvider}
              disabled={!canAdd}
              size="icon"
              variant="outline"
              aria-label={t("proxy.failoverQueue.addProvider", {
                defaultValue: "添加到故障转移队列",
              })}
            >
              {addToQueue.isPending ? (
                <Loader2 className="h-4 w-4 animate-spin" />
              ) : (
                <Plus className="h-4 w-4" />
              )}
            </Button>
          </div>
        ))}

      {/* 队列列表 */}
      {!queue || queue.length === 0 ? (
        <div className="rounded-lg border border-dashed border-muted-foreground/40 p-8 text-center">
          <p className="text-sm text-muted-foreground">
            {disabled
              ? t("proxy.failoverQueue.emptyReadOnly", "队列为空（只读）。")
              : t(
                  "proxy.failoverQueue.empty",
                  "队列为空。直接开启时，当前线路将成为第一条。",
                )}
          </p>
        </div>
      ) : (
        <div className="space-y-2">
          {queue.map((item, index) => (
            <QueueItem
              key={item.providerId}
              item={item}
              index={index}
              disabled={
                disabled ||
                busy ||
                (isFailoverEnabled === true && queue.length === 1)
              }
              onRemove={handleRemoveProvider}
              isRemoving={removeFromQueue.isPending}
            />
          ))}
        </div>
      )}

      {/* 队列说明 */}
      {queue && queue.length > 0 && (
        <p className="text-xs text-muted-foreground">
          {!disabled && isFailoverEnabled && queue.length === 1
            ? t(
                "proxy.failoverQueue.lastRequired",
                "自动故障转移至少需要一条线路。请先添加其他线路或关闭自动故障转移。",
              )
            : t("proxy.failoverQueue.orderHint", "顺序与「线路」页一致。")}
        </p>
      )}
    </div>
  );
}

interface QueueItemProps {
  item: FailoverQueueItem;
  index: number;
  disabled: boolean;
  onRemove: (providerId: string) => void;
  isRemoving: boolean;
}

function QueueItem({
  item,
  index,
  disabled,
  onRemove,
  isRemoving,
}: QueueItemProps) {
  const { t } = useTranslation();

  return (
    <div
      className={cn(
        "flex items-center gap-3 rounded-lg border bg-card p-3 transition-colors",
      )}
    >
      {/* 序号 */}
      <div className="flex h-6 w-6 items-center justify-center rounded-full bg-muted text-xs font-medium">
        {index + 1}
      </div>

      {/* 供应商名称 */}
      <div className="flex-1 min-w-0">
        <span className="text-sm font-medium truncate block">
          {item.providerName}
          {item.providerNotes && (
            <span className="ml-1 text-xs text-muted-foreground">
              ({item.providerNotes})
            </span>
          )}
        </span>
      </div>

      {/* 删除按钮 */}
      <Button
        variant="ghost"
        size="icon"
        className="h-8 w-8 text-muted-foreground hover:text-destructive"
        onClick={() => onRemove(item.providerId)}
        disabled={disabled || isRemoving}
        aria-label={t("common.delete", "删除")}
      >
        {isRemoving ? (
          <Loader2 className="h-4 w-4 animate-spin" />
        ) : (
          <Trash2 className="h-4 w-4" />
        )}
      </Button>
    </div>
  );
}
