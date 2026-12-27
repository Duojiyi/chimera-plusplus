import type { TFunction } from "i18next";
import { toast } from "sonner";
import { settingsApi } from "@/lib/api";
import type {
  CodexImportReview,
  UntrustedConfigReport,
} from "@/lib/api/settings";

export function describeCodexImportReview(
  review: CodexImportReview,
  t: TFunction,
): string[] {
  const none = t("settings.codexImportReview.none", { defaultValue: "无" });
  const line = (name: string, report: UntrustedConfigReport) =>
    t("settings.codexImportReview.line", {
      defaultValue: "{{name}}：已移除 {{removed}}；待确认 {{confirm}}",
      name,
      removed: report.stripped.join(", ") || none,
      confirm: report.needsConfirmation.join(", ") || none,
    });
  const lines = review.providers.map((provider) =>
    line(provider.name, provider),
  );
  if (review.commonConfig) {
    lines.push(
      line(
        t("settings.codexImportReview.commonConfig", {
          defaultValue: "通用配置",
        }),
        review.commonConfig,
      ),
    );
  }
  return lines;
}

/**
 * MH-13b: after an import, restore or cloud download, the backend holds back
 * the Codex live sync when the imported config needed sanitizing. Show what
 * changed (names only) and sync Codex only when the user confirms.
 */
export async function promptCodexImportReview(t: TFunction): Promise<void> {
  let review: CodexImportReview | null;
  try {
    review = await settingsApi.getCodexImportReview();
  } catch {
    toast.error(
      t("settings.codexImportReview.readFailed", {
        defaultValue:
          "无法读取 Codex 审核状态，请在「备份与恢复 → 应用数据库」重试。",
      }),
    );
    return;
  }
  if (!review) {
    window.dispatchEvent(new Event("chimera-codex-review-changed"));
    return;
  }
  const { reviewId } = review;
  let confirming = false;

  toast.warning(
    t("settings.codexImportReview.title", {
      defaultValue: "导入的 Codex 配置需要确认",
    }),
    {
      description: [
        t("settings.codexImportReview.description", {
          defaultValue:
            "尚未同步到 Codex。供应商不应携带的设置已移除；未知环境变量会保留，确认后才生效。",
        }),
        ...describeCodexImportReview(review, t),
      ].join("\n"),
      id: "codex-import-review",
      duration: Infinity,
      closeButton: true,
      // Keeps the review's line breaks and a one-line confirm button.
      className: "codex-import-review-toast",
      action: {
        label: t("settings.codexImportReview.confirm", {
          defaultValue: "确认并同步",
        }),
        onClick: async () => {
          if (confirming) return;
          confirming = true;
          try {
            await settingsApi.confirmCodexImportSync(reviewId);
            toast.success(
              t("settings.codexImportReview.synced", {
                defaultValue: "Codex 配置已同步",
              }),
            );
          } catch (error) {
            // Native errors can carry a local path or config contents. Display
            // only a product message and retain the retry entry in Settings.
            const message = String(error).includes("批次已变化")
              ? t("settings.codexImportReview.changed", {
                  defaultValue: "导入批次已变化，请重新审核当前批次。",
                })
              : t("settings.codexImportReview.retry", {
                  defaultValue:
                    "请检查当前线路并停止本地接管，在「备份与恢复 → 应用数据库」重新审核，无需重复恢复。",
                });
            toast.error(
              t("settings.codexImportReview.syncFailed", {
                defaultValue: "Codex 同步失败：{{message}}",
                message,
              }),
            );
          } finally {
            confirming = false;
            window.dispatchEvent(new Event("chimera-codex-review-changed"));
          }
        },
      },
    },
  );
}
