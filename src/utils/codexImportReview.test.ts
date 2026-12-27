import type { TFunction } from "i18next";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  describeCodexImportReview,
  promptCodexImportReview,
} from "./codexImportReview";

const {
  toastWarning,
  getCodexImportReview,
  confirmCodexImportSync,
  toastError,
} = vi.hoisted(() => ({
  toastWarning: vi.fn(),
  confirmCodexImportSync: vi.fn(),
  toastError: vi.fn(),
  getCodexImportReview: vi.fn(),
}));

vi.mock("sonner", () => ({
  toast: { warning: toastWarning, success: vi.fn(), error: toastError },
}));
vi.mock("@/lib/api", () => ({
  settingsApi: { getCodexImportReview, confirmCodexImportSync },
}));

// Render `{{var}}` placeholders of the default value, like i18next would.
const t = ((key: string, options?: Record<string, string>) =>
  (options?.defaultValue ?? key).replace(
    /\{\{(\w+)\}\}/g,
    (_, name: string) => options?.[name] ?? "",
  )) as unknown as TFunction;

describe("codex import review", () => {
  beforeEach(() => {
    toastWarning.mockReset();
    getCodexImportReview.mockReset();
    confirmCodexImportSync.mockReset().mockResolvedValue(undefined);
    toastError.mockReset();
  });

  it("lists every affected line and the common config by key name", () => {
    const lines = describeCodexImportReview(
      {
        reviewId: "first",
        providers: [
          {
            id: "a",
            name: "Relay",
            stripped: ["notify", "approval_policy"],
            needsConfirmation: [],
          },
          {
            id: "b",
            name: "Other",
            stripped: [],
            needsConfirmation: ["RELAY_API_KEY"],
          },
        ],
        commonConfig: { stripped: ["hooks"], needsConfirmation: [] },
      },
      t,
    );
    expect(lines).toEqual([
      "Relay：已移除 notify, approval_policy；待确认 无",
      "Other：已移除 无；待确认 RELAY_API_KEY",
      "通用配置：已移除 hooks；待确认 无",
    ]);
  });

  it("stays silent when nothing is pending", async () => {
    getCodexImportReview.mockResolvedValue(null);
    await promptCodexImportReview(t);
    expect(toastWarning).not.toHaveBeenCalled();
  });

  it("binds a delayed action to the displayed batch, keeps failures private and allows retry", async () => {
    getCodexImportReview
      .mockResolvedValueOnce({ reviewId: "one", providers: [] })
      .mockResolvedValue({ reviewId: "two", providers: [] });
    confirmCodexImportSync.mockRejectedValueOnce(
      new Error("private-config-path"),
    );
    await promptCodexImportReview(t);
    const first = toastWarning.mock.calls[0][1].action;
    await promptCodexImportReview(t);
    await first.onClick();
    expect(confirmCodexImportSync).toHaveBeenCalledExactlyOnceWith("one");
    expect(toastError).toHaveBeenCalled();
    expect(JSON.stringify(toastError.mock.calls)).not.toContain(
      "private-config-path",
    );
    await toastWarning.mock.calls[1][1].action.onClick();
    expect(confirmCodexImportSync).toHaveBeenLastCalledWith("two");
  });

  it("asks before syncing when a review is pending", async () => {
    getCodexImportReview.mockResolvedValue({
      reviewId: "batch",
      providers: [
        { id: "a", name: "Relay", stripped: ["notify"], needsConfirmation: [] },
      ],
    });
    await promptCodexImportReview(t);
    expect(toastWarning).toHaveBeenCalledTimes(1);
    const options = toastWarning.mock.calls[0][1];
    expect(options.description).toContain("Relay：已移除 notify");
    expect(options.action.label).toBe("确认并同步");
    // Styled so the "\n"-joined list keeps its breaks (NewSettingsView.css).
    expect(options.className).toBe("codex-import-review-toast");
  });
});
