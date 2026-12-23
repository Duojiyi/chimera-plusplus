import { describe, expect, it } from "vitest";
import { providerBalanceDisplay } from "@/lib/providerBalance";

describe("providerBalanceDisplay", () => {
  const key = { planName: "OpenRouter Key", unit: "USD" };

  it("distinguishes key usage from available funds, including zero", () => {
    expect(providerBalanceDisplay({ ...key, used: 0 })).toEqual({
      label: "Key 累计用量",
      value: "0USD",
    });
    expect(providerBalanceDisplay({ ...key, used: 3, remaining: 0 })).toEqual({
      label: "Key 剩余额度",
      value: "0USD",
    });
    expect(providerBalanceDisplay(key).value).toBe("暂无余额数据");
  });

  it("preserves account balances and unlimited plans", () => {
    expect(providerBalanceDisplay({ remaining: 1.5, unit: "USD" })).toEqual({
      label: "线路余额",
      value: "1.5USD",
    });
    expect(
      providerBalanceDisplay({
        extra: "account_balance_points=1300;unlimited_quota=true",
        remaining: 1300,
        unit: "点",
      }).value,
    ).toBe("1,300.00点");
    expect(
      providerBalanceDisplay({ extra: "unlimited_quota=true" }).value,
    ).toBe("不限量");
  });
});
