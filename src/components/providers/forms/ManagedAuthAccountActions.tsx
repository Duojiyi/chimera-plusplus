import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@/components/ui/dialog";

type Removal = { id: string; name: string } | "all";

export function useManagedAuthAccountActions(auth: {
  removeAccountAsync: (id: string) => Promise<boolean>;
  logoutAsync: () => Promise<boolean>;
  refreshStatus: () => Promise<void>;
  setDefaultAccountAsync: (id: string) => Promise<boolean>;
  statusReadFailed?: boolean;
}) {
  const { t } = useTranslation();
  const [confirmation, setConfirmation] = useState<Removal | null>(null);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const operation = useRef(false);
  const trigger = useRef<HTMLElement | null>(null);
  const fallbackFocus = useRef<HTMLDivElement | null>(null);

  const run = async (
    action: () => Promise<boolean | void>,
    failure: string,
    keepError = false,
  ) => {
    if (operation.current) return;
    operation.current = true;
    setPending(true);
    if (!keepError) setError(null);
    try {
      const confirmed = await action();
      setError(
        confirmed === false
          ? t(
              "managedAuth.writeSucceededReadFailed",
              "账号变更已保存，但未能刷新账号状态。只需重新读取，无需重复操作。",
            )
          : null,
      );
      setConfirmation(null);
    } catch {
      // Errors from account services may include sensitive request details.
      setError(failure);
      setConfirmation(null);
    } finally {
      operation.current = false;
      setPending(false);
    }
  };

  const confirm = (target: Removal, element: HTMLElement) => {
    trigger.current = element;
    setConfirmation(target);
  };
  const setDefault = (id: string) =>
    void run(
      () => auth.setDefaultAccountAsync(id),
      t(
        "managedAuth.defaultChangeFailed",
        "未能更改全局默认账号。请刷新账号状态后重试。",
      ),
    );

  const notice =
    error ??
    (auth.statusReadFailed
      ? t(
          "managedAuth.statusReadFailed",
          "无法读取最新账号状态。请刷新后再确认。",
        )
      : null);
  const controls = (
    <div ref={fallbackFocus} tabIndex={-1}>
      {notice && (
        <div className="space-y-2">
          <p role="alert" className="text-sm text-destructive">
            {notice}
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={pending}
            onClick={() =>
              void run(
                auth.refreshStatus,
                t(
                  "managedAuth.refreshFailed",
                  "无法刷新账号状态，请稍后重试。",
                ),
                true,
              )
            }
          >
            {t("managedAuth.refreshStatus", "刷新账号状态")}
          </Button>
        </div>
      )}
      <Dialog
        open={confirmation !== null}
        onOpenChange={(open) => {
          if (!open && !operation.current) setConfirmation(null);
        }}
      >
        <DialogContent
          zIndex="nested"
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            if (trigger.current?.isConnected) trigger.current.focus();
            else fallbackFocus.current?.focus();
          }}
        >
          <DialogTitle>
            {confirmation === "all"
              ? t("managedAuth.confirmRemoveAll", "移除此认证方式的所有账号？")
              : t("managedAuth.confirmRemoveOne", "移除账号 {{name}}？", {
                  name: confirmation?.name,
                })}
          </DialogTitle>
          <DialogDescription>
            {t(
              "managedAuth.removeImpact",
              "这是全局操作。明确绑定的线路不会自动改绑；跟随全局默认的线路可能改用其他账号。",
            )}
          </DialogDescription>
          <div className="flex justify-end gap-2">
            <Button
              type="button"
              variant="outline"
              disabled={pending}
              onClick={() => setConfirmation(null)}
            >
              {t("common.cancel", "取消")}
            </Button>
            <Button
              type="button"
              variant="destructive"
              disabled={pending}
              onClick={() => {
                if (confirmation === null) return;
                const target = confirmation;
                void run(
                  () =>
                    target === "all"
                      ? auth.logoutAsync()
                      : auth.removeAccountAsync(target.id),
                  t(
                    "managedAuth.removalFailed",
                    "无法确认账号移除结果，当前线路的选择未更改。请刷新账号状态后重试。",
                  ),
                );
              }}
            >
              {pending
                ? t("managedAuth.removing", "正在移除…")
                : t("managedAuth.confirmRemoval", "确认移除")}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </div>
  );
  return { confirm, setDefault, pending, controls };
}
