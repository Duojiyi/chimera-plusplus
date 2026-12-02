import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import {
  SubscriptionQuotaView,
  TIER_I18N_KEYS,
} from "@/components/SubscriptionQuotaFooter";
import type { SubscriptionQuota } from "@/types/subscription";
import zh from "@/i18n/locales/zh.json";
import en from "@/i18n/locales/en.json";
import zhTW from "@/i18n/locales/zh-TW.json";
import ja from "@/i18n/locales/ja.json";

const AGY_TIERS = [
  "agy_gemini_five_hour",
  "agy_gemini_weekly",
  "agy_gemini_argon_weekly",
  "agy_third_party_five_hour",
  "agy_third_party_weekly",
] as const;

const KIMI_MONTHLY_TIERS = ["kimi_monthly_total", "kimi_monthly_code"] as const;

function makeQuota(
  tiers: Array<{ name: string; utilization: number }>,
): SubscriptionQuota {
  return {
    tool: "agy",
    credentialStatus: "valid",
    credentialMessage: null,
    success: true,
    tiers: tiers.map((tier) => ({
      name: tier.name,
      utilization: tier.utilization,
      resetsAt: null,
    })),
    extraUsage: null,
    error: null,
    queriedAt: Date.now(),
  };
}

describe("SubscriptionQuotaView tier coverage (R1B-02)", () => {
  it("maps all Antigravity and Kimi monthly tier keys in TIER_I18N_KEYS and all 4 locales", () => {
    const locales = { zh, en, "zh-TW": zhTW, ja } as const;

    for (const tierName of [...AGY_TIERS, ...KIMI_MONTHLY_TIERS]) {
      const i18nKey = TIER_I18N_KEYS[tierName];
      expect(i18nKey, tierName).toBeDefined();
      const subKey = i18nKey.replace(/^subscription\./, "");
      for (const [localeName, bundle] of Object.entries(locales)) {
        const value = (bundle.subscription as Record<string, string>)[subKey];
        expect(value, `${localeName}:${i18nKey}`).toBeTruthy();
      }
    }
  });

  it("renders all 5 Antigravity quota tiers instead of returning null", () => {
    const quota = makeQuota([
      { name: "agy_gemini_five_hour", utilization: 25 },
      { name: "agy_gemini_weekly", utilization: 40 },
      { name: "agy_gemini_argon_weekly", utilization: 15 },
      { name: "agy_third_party_five_hour", utilization: 60 },
      { name: "agy_third_party_weekly", utilization: 80 },
    ]);

    const { rerender } = render(
      <SubscriptionQuotaView
        quota={quota}
        loading={false}
        refetch={vi.fn()}
        appIdForExpiredHint="agy"
      />,
    );

    for (const tierName of AGY_TIERS) {
      expect(screen.getByText(TIER_I18N_KEYS[tierName])).toBeInTheDocument();
    }

    rerender(
      <SubscriptionQuotaView
        quota={quota}
        loading={false}
        refetch={vi.fn()}
        appIdForExpiredHint="agy"
        inline
      />,
    );

    for (const tierName of AGY_TIERS) {
      expect(
        screen.getByText(`${TIER_I18N_KEYS[tierName]}:`),
      ).toBeInTheDocument();
    }
  });

  it("renders Kimi monthly total and code quota tiers", () => {
    const quota = makeQuota([
      { name: "kimi_monthly_total", utilization: 35 },
      { name: "kimi_monthly_code", utilization: 72 },
    ]);

    render(
      <SubscriptionQuotaView
        quota={quota}
        loading={false}
        refetch={vi.fn()}
        appIdForExpiredHint="kimi"
      />,
    );

    expect(
      screen.getByText(TIER_I18N_KEYS.kimi_monthly_total),
    ).toBeInTheDocument();
    expect(
      screen.getByText(TIER_I18N_KEYS.kimi_monthly_code),
    ).toBeInTheDocument();
  });

  it("falls back to displaying raw tier.name for unknown future tiers", () => {
    const quota = makeQuota([{ name: "future_custom_tier", utilization: 50 }]);

    const { rerender } = render(
      <SubscriptionQuotaView
        quota={quota}
        loading={false}
        refetch={vi.fn()}
        appIdForExpiredHint="claude"
      />,
    );

    expect(screen.getByText("future_custom_tier")).toBeInTheDocument();
    expect(screen.getByText("50%")).toBeInTheDocument();

    rerender(
      <SubscriptionQuotaView
        quota={quota}
        loading={false}
        refetch={vi.fn()}
        appIdForExpiredHint="claude"
        inline
      />,
    );

    expect(screen.getByText("future_custom_tier:")).toBeInTheDocument();
  });
});

describe("Locale data path branding (R1B-19)", () => {
  it("uses .chimera-plus-plus and chimera-plus-plus.log across all 4 locales", () => {
    for (const [localeName, bundle] of Object.entries({
      zh,
      en,
      "zh-TW": zhTW,
      ja,
    })) {
      expect(bundle.confirm.unifyCodexHistory.message, localeName).toContain(
        ".chimera-plus-plus/backups",
      );
      expect(bundle.confirm.unifyCodexHistory.message, localeName).not.toContain(
        ".cc-switch/backups",
      );
      expect(
        bundle.settings.advanced.logConfig.enabledDescription,
        localeName,
      ).toContain("chimera-plus-plus.log");
      expect(
        bundle.settings.advanced.logConfig.enabledDescription,
        localeName,
      ).not.toContain("cc-switch.log");
      expect(bundle.settings.browsePlaceholderApp, localeName).toContain(
        ".chimera-plus-plus",
      );
      expect(bundle.settings.browsePlaceholderApp, localeName).not.toContain(
        ".cc-switch",
      );
    }
  });
});
